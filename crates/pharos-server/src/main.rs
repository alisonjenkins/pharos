use actix_cors::Cors;
use actix_web::{web, App, HttpServer};
use clap::Parser;
use pharos_cache::{HlsSegmentCache, ImageCache, SubtitleCache, TrickplayCache};
use pharos_discovery::live_tv::build_backend as build_live_tv_backend;
use pharos_server::{
    cli::{AdminOp, Cli, Cmd},
    config::Config,
    health::{ReadinessError, ReadinessHandle},
    middleware::{LowercasePath, RedMetrics},
    obs, router,
    state::{AppState, Stores},
    sync_resolver,
};
use pharos_sync::{ws::TokenResolverData, GroupRegistry};
use std::io::Write;
use tracing_actix_web::TracingLogger;

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc's build-time options, read once at its first allocation. A
/// background thread returns dirty pages after about a second instead of on
/// the next allocation, and muzzy pages are released at once, so RSS falls
/// back soon after a burst of requests ends. `MALLOC_CONF` in the environment
/// still overrides any of these.
#[cfg(target_os = "linux")]
#[unsafe(export_name = "malloc_conf")]
static MALLOC_CONF: MallocConf =
    MallocConf(c"background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0".as_ptr());

#[cfg(target_os = "linux")]
#[repr(transparent)]
struct MallocConf(*const std::ffi::c_char);

// SAFETY: the pointer is to a 'static, immutable C string literal.
#[cfg(target_os = "linux")]
unsafe impl Sync for MallocConf {}

#[derive(Debug, thiserror::Error)]
enum AppError {
    #[error("config: {0}")]
    Config(#[from] pharos_server::config::ConfigError),
    #[error("obs: {0}")]
    Obs(#[from] obs::ObsError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("readiness: {0}")]
    Readiness(#[from] ReadinessError),
    #[error("store: {0}")]
    Store(#[from] pharos_store_sqlx::StoreError),
    #[error("domain: {0}")]
    Domain(#[from] pharos_core::DomainError),
    #[error("{0}")]
    Ui(#[from] pharos_server::ui::UiBundleError),
    #[error("{0}")]
    Usage(&'static str),
}

/// LIB-C1 — reconcile the `libraries` table from `[media]` config and
/// backfill `media_items.library_id` by path-prefix, returning the typed
/// libraries for `AppState`. Idempotent: re-runs on every boot, upserting
/// one row per configured root/typed-library (the typed kind/name winning
/// for a path listed both ways) and re-pointing each item's library_id.
async fn reconcile_libraries(
    stores: &Stores,
    cfg: &Config,
) -> Result<Vec<pharos_core::Library>, AppError> {
    use pharos_core::LibraryStore;
    use pharos_server::api::jellyfin::items::library_id_for_root;
    for (name, path, kind) in cfg.media.library_specs() {
        let wire_id = library_id_for_root(&path);
        stores
            .upsert_library(&name, &path.to_string_lossy(), kind, &wire_id)
            .await?;
    }
    let assigned = stores.backfill_library_ids().await?;
    let libraries = stores.libraries().await?;
    tracing::info!(
        libraries = libraries.len(),
        items_assigned = assigned.assigned,
        items_restamped = assigned.changed,
        "reconciled typed libraries"
    );
    Ok(libraries)
}

/// Where the probe-failure memo lives, and the memo itself.
///
/// Beside the transcode cache, which is the retained volume every other derived
/// artefact already uses. Falls back to a temp dir so a deployment without a
/// configured cache still gets the skip within one process — it just does not
/// survive a restart, which is exactly the behaviour that existed before.
///
/// Keyed on `PROBE_SCHEMA_VERSION`: a probe change can be a BUG FIX, so a
/// previously-unparseable file must be re-tried when the prober changes.
use pharos_scanner::probe_memo::ProbeMemo;

fn probe_memo_for(cfg: &pharos_server::config::Config) -> std::sync::Arc<ProbeMemo> {
    let dir = cfg
        .server
        .transcode_cache_dir
        .clone()
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join(".probe_failures.json");
    let memo = ProbeMemo::load(path, pharos_core::PROBE_SCHEMA_VERSION);
    tracing::info!(
        path = %memo.path().display(),
        known_bad = memo.len(),
        "probe-failure memo loaded; delete this file to force a re-probe of every unreadable file"
    );
    std::sync::Arc::new(memo)
}

/// Where the container-integrity verdicts live. Beside the probe memo, for the
/// same reason: an operator who wants the whole library re-read deletes the
/// file, and has to be told where it is.
#[cfg(all(unix, feature = "ffmpeg-lib"))]
fn integrity_memo_for(
    cfg: &pharos_server::config::Config,
) -> std::sync::Arc<pharos_server::integrity_memo::IntegrityMemo> {
    use pharos_server::integrity_memo::{IntegrityMemo, INTEGRITY_SCAN_VERSION};
    let dir = cfg
        .server
        .transcode_cache_dir
        .clone()
        .unwrap_or_else(std::env::temp_dir);
    let memo = IntegrityMemo::load(dir.join(".integrity.json"), INTEGRITY_SCAN_VERSION);
    let damaged = memo.damaged().len();
    tracing::info!(
        path = %memo.path().display(),
        scanned = memo.len(),
        damaged,
        "integrity memo loaded; delete this file to force a full re-read of every file"
    );
    std::sync::Arc::new(memo)
}

#[actix_web::main]
async fn main() -> Result<(), AppError> {
    let cli = Cli::parse();
    let cfg = Config::from_path(&cli.config)?.apply_env();
    obs::init_with_sampling(
        &cfg.obs.log_level,
        cfg.obs.otlp_endpoint.as_deref(),
        cfg.obs.sampling_ratio,
    )?;

    match cli.cmd {
        Cmd::Serve => serve(cfg).await?,
        Cmd::Scan { force } => scan(&cfg, force).await?,
        Cmd::Admin { op } => match op {
            AdminOp::PrintConfig => {
                let stdout = std::io::stdout();
                let mut lock = stdout.lock();
                writeln!(lock, "{cfg:#?}")?;
            }
            AdminOp::CreateUser {
                name,
                password,
                admin,
            } => create_user(&cfg, &name, &password, admin).await?,
            AdminOp::ResetPassword { name, password } => {
                reset_password(&cfg, &name, &password).await?
            }
            AdminOp::EnableUser { name } => enable_user(&cfg, &name).await?,
            #[cfg(debug_assertions)]
            AdminOp::SeedPlaywrightUser => seed_playwright_user(&cfg).await?,
            #[cfg(debug_assertions)]
            AdminOp::CreatePlaywrightUser => create_playwright_user(&cfg).await?,
            #[cfg(feature = "postgres")]
            AdminOp::DbMigrate { to } => db_migrate(&cfg, &to).await?,
        },
    }
    Ok(())
}

async fn scan(cfg: &Config, force: bool) -> Result<(), AppError> {
    #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
    use pharos_scanner::FfmpegProber;
    use pharos_scanner::FsScanner;

    // LIB-C1 — the union of `[media].roots` + any `[[media.libraries]]`
    // paths, so a path declared only as a typed library is still scanned.
    let scan_roots = cfg.media.scan_roots();
    if scan_roots.is_empty() {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        writeln!(
            lock,
            "no [media].roots configured — nothing to scan. Add roots = [\"…\"] to config.toml."
        )?;
        return Ok(());
    }

    let stores = Stores::connect_with(&cfg.database.url, cfg.database.pool()).await?;
    let cli_memo = probe_memo_for(cfg);
    // P48 — `ffmpeg-lib` build probes in-process via a resident libav
    // worker (no ffprobe fork per file); the spawn build keeps ffprobe.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    let scanner = FsScanner::new(pharos_scanner::LibavProber::with_discovered_bin())
        .with_rate_limit_ms(cfg.server.scan_rate_limit_ms)
        .with_probe_concurrency_opt(cfg.server.scan_probe_concurrency)
        .with_probe_memo(cli_memo.clone())
        .with_series_identity_repair(cfg.metadata.series_identity_repair)
        .with_course_roots(cfg.media.course_roots())
        .with_force(force);
    #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
    let scanner = FsScanner::new(FfmpegProber::new())
        .with_rate_limit_ms(cfg.server.scan_rate_limit_ms)
        .with_probe_concurrency_opt(cfg.server.scan_probe_concurrency)
        .with_probe_memo(cli_memo.clone())
        .with_series_identity_repair(cfg.metadata.series_identity_repair)
        .with_course_roots(cfg.media.course_roots())
        .with_force(force);
    // 004-books — the CLI scan writes book covers too. Without this a
    // `pharos scan` would index books with no tiles and the next server-side
    // pass would skip them as unchanged, so the library stays cover-less until
    // someone thinks to run `--force`.
    let scanner = match cfg.server.image_cache_dir.clone() {
        Some(dir) => scanner.with_cover_sink(std::sync::Arc::new(
            pharos_server::book_cover::ImageCacheCoverSink::new(
                pharos_cache::image_cache::ImageCache::new(dir),
            ),
        )),
        None => scanner,
    };

    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    // LIB-A4 — drive the incremental `scan_into` path so the CLI gets the
    // structured outcome (added/updated/removed/skipped) plus the same
    // skip-unchanged + deletion-reconciliation behaviour the admin refresh
    // already uses, then print a per-run summary.
    let mut total_added: usize = 0;
    let mut total_updated: usize = 0;
    let mut total_removed: usize = 0;
    let mut total_skipped: usize = 0;
    for root in &scan_roots {
        writeln!(lock, "scanning {}…", root.display())?;
        match scanner.scan_into(root.as_path(), &stores).await {
            Ok(outcome) => {
                writeln!(
                    lock,
                    "  added={} updated={} removed={} skipped={}",
                    outcome.added.len(),
                    outcome.updated.len(),
                    outcome.removed.len(),
                    outcome.skipped,
                )?;
                total_added += outcome.added.len();
                total_updated += outcome.updated.len();
                total_removed += outcome.removed.len();
                total_skipped += outcome.skipped;
                if let Some(e) = &outcome.sweep_error {
                    writeln!(
                        lock,
                        "  deletion sweep failed, scan again to finish it: {e}"
                    )?;
                }
                if let Some(e) = &outcome.finish_error {
                    writeln!(lock, "  could not record the scan's end: {e}")?;
                }
            }
            Err(e) => writeln!(lock, "  scan failed: {e}")?,
        }
    }
    writeln!(
        lock,
        "scan complete: added={total_added} updated={total_updated} removed={total_removed} skipped={total_skipped}",
    )?;
    Ok(())
}

#[cfg(debug_assertions)]
async fn seed_playwright_user(cfg: &Config) -> Result<(), AppError> {
    use pharos_core::{SecretString, UserId, UserPolicy, UserRecord, UserStore};
    use pharos_server::auth::BuiltinAuth;

    let stores = Stores::connect_with(&cfg.database.url, cfg.database.pool()).await?;
    let auth = BuiltinAuth::new(stores.clone());

    let hash = auth
        .hash_password_off_worker(&SecretString::new("playwright-test-pw"))
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?;
    let user = UserRecord {
        id: UserId::new(),
        name: "playwright".into(),
        password_hash: hash,
        policy: UserPolicy {
            admin: true,
            ..Default::default()
        },
    };
    if let Err(e) = stores.create(user).await {
        if !matches!(e, pharos_core::AuthError::Conflict) {
            return Err(AppError::Io(std::io::Error::other(e.to_string())));
        }
    }

    // Fixtures live under /tmp/pharos-playwright-media (base clip + subtitle
    // sidecars); the servable copies land in the first configured media root
    // (writable in prod / containers), falling back to the fixture dir for the
    // devShell case.
    let fixture_dir = std::path::PathBuf::from("/tmp/pharos-playwright-media");
    let target_dir = cfg
        .media
        .roots
        .first()
        .cloned()
        .unwrap_or_else(|| fixture_dir.clone());
    let paths = generate_seed_fixtures(&fixture_dir, &target_dir).await?;
    register_seed_items(&stores, &paths).await?;
    // Probe the multitrack clip so PlaybackInfo advertises its 2 audio + 2
    // subtitle streams. jellyfin-web hides the audio/subtitle track buttons
    // for a single-track source, so the swap scenario needs the real stream
    // list; register_seed_items writes an empty probe (pure DB, no ffmpeg).
    seed_probe_multitrack(&stores, &paths.multitrack).await?;
    for name in DIAGNOSTICS_SEED_USERS {
        seed_diagnostics_user(&stores, &auth, name).await?;
    }

    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    writeln!(
        lock,
        "seeded: user='playwright' password='playwright-test-pw' (admin), 12 items \
         (incl. 3-episode series + a second show + multitrack + epub + cbz + pdf), fixture={}",
        paths.movie.display()
    )?;
    writeln!(
        lock,
        "seeded: users {DIAGNOSTICS_SEED_USERS:?} (password '<name>-test-pw') \
         with diagnostics opted in"
    )?;
    Ok(())
}

/// How often expired problem reports are swept; retention is in days, so
/// an hour late is harmless.
const REPORT_EXPIRY_PERIOD: std::time::Duration = std::time::Duration::from_secs(3600);

/// Seed users who have opted in to sending diagnostics (spec 016), so the
/// watch-together e2e tests can see their client events reach the server.
/// `playwright` keeps the default (off).
#[cfg(debug_assertions)]
const DIAGNOSTICS_SEED_USERS: [&str; 2] = ["together-a", "together-b"];

/// Creates `name` (password `<name>-test-pw`, not admin) unless it exists,
/// then sets its `diagnostics.opt_in` pref to `true`, the value Settings →
/// Privacy writes.
#[cfg(debug_assertions)]
async fn seed_diagnostics_user(
    stores: &Stores,
    auth: &pharos_server::auth::BuiltinAuth<Stores>,
    name: &str,
) -> Result<(), AppError> {
    use pharos_core::{SecretString, UserId, UserPolicy, UserPrefStore, UserRecord, UserStore};

    let io = |e: String| AppError::Io(std::io::Error::other(e));
    let hash = auth
        .hash_password_off_worker(&SecretString::new(format!("{name}-test-pw")))
        .await
        .map_err(|e| io(e.to_string()))?;
    let user = UserRecord {
        id: UserId::new(),
        name: name.into(),
        password_hash: hash,
        policy: UserPolicy::default(),
    };
    match stores.create(user).await {
        Ok(()) | Err(pharos_core::AuthError::Conflict) => {}
        Err(e) => return Err(io(e.to_string())),
    }
    let id = stores
        .lookup_by_name(name)
        .await
        .map_err(|e| io(format!("seeded user {name} not found: {e}")))?
        .id;
    stores
        .set_user_pref(id, "diagnostics.opt_in", b"true")
        .await
        .map_err(|e| io(format!("diagnostics opt-in for {name}: {e}")))?;
    Ok(())
}

/// On-disk paths of the seed fixtures, produced by [`generate_seed_fixtures`]
/// and consumed by [`register_seed_items`]. Single-track VP9/Opus clips for
/// ids 1–7; a dual-audio + 2-subtitle Matroska clip for id 8.
#[cfg(debug_assertions)]
struct SeedPaths {
    movie: std::path::PathBuf,
    movie2: std::path::PathBuf,
    episode_legacy: std::path::PathBuf,
    audio: std::path::PathBuf,
    series_eps: [std::path::PathBuf; 3],
    /// One episode of a second show, so a TV library has two series to sort.
    other_show_ep: std::path::PathBuf,
    multitrack: std::path::PathBuf,
    /// 004-books — a real, minimal epub so `books.spec.ts` can drive
    /// jellyfin-web's `bookPlayer` (epub.js) against unmodified client code.
    /// Built by hand rather than by ffmpeg, which cannot produce one.
    epub: std::path::PathBuf,
    /// 004-books — a real `.cbz` so `books.spec.ts` can drive jellyfin-web's
    /// `comicsPlayer` (libarchive.js + Swiper). Its two pages have DIFFERENT
    /// dimensions, which is how the spec tells one from the other after a page
    /// turn — a slide index alone would advance even if both images failed to
    /// decode.
    cbz: std::path::PathBuf,
    /// 004-books — a real `.pdf` so `books.spec.ts` can drive jellyfin-web's
    /// `pdfPlayer` (pdf.js), the THIRD reader behind the same `Book` gate and
    /// the only one that rasterises into a canvas.
    pdf: std::path::PathBuf,
}

/// Register the seed media rows (pure DB — no ffmpeg). Ids 1–4 keep their
/// legacy shapes so the existing crawl / console specs stay green; ids 5–7
/// form one 3-episode series (for next/prev-episode SyncPlay tests); id 8 is
/// the dual-audio / 2-subtitle clip (for the audio/subtitle-swap test).
#[cfg(debug_assertions)]
async fn register_seed_items(stores: &Stores, paths: &SeedPaths) -> Result<(), AppError> {
    use pharos_core::{MediaItem, MediaKind, MediaStore};

    let legacy: [(u64, MediaKind, &std::path::PathBuf); 4] = [
        (1, MediaKind::Movie, &paths.movie),
        (2, MediaKind::Movie, &paths.movie2),
        (3, MediaKind::Episode, &paths.episode_legacy),
        (4, MediaKind::Audio, &paths.audio),
    ];
    for (id, kind, path) in legacy {
        let item = MediaItem {
            id,
            path: path.clone(),
            title: format!("Playwright Title {id}"),
            kind,
            ..Default::default()
        };
        let _ = stores.put(item).await;
    }

    // 3-episode series (ids 5-7) and one episode of a second show (id 12),
    // laid out `TV/<Show>/Season 01/<Show> - S01E0N` so the startup rescan
    // parses the same name, season and folder the seed records here.
    let episodes = paths
        .series_eps
        .iter()
        .enumerate()
        .map(|(idx, path)| (5 + idx as u64, path))
        .chain([(12, &paths.other_show_ep)]);
    for (id, path) in episodes {
        let series = pharos_scanner::fs::parse_series_info(path);
        let title = path
            .file_stem()
            .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
        let item = MediaItem {
            id,
            path: path.clone(),
            title,
            kind: MediaKind::Episode,
            series,
            ..Default::default()
        };
        let _ = stores.put(item).await;
    }

    // Dual-audio + 2-subtitle clip (id 8) for the swap scenario.
    let multitrack = MediaItem {
        id: 8,
        path: paths.multitrack.clone(),
        title: "Playwright Multitrack".into(),
        kind: MediaKind::Movie,
        ..Default::default()
    };
    let _ = stores.put(multitrack).await;

    // 004-books — a real epub (id 9) so books.spec.ts can drive jellyfin-web's
    // bookPlayer. The BookMeta mirrors what the scanner's epub reader extracts
    // from this exact fixture, so the seeded row and a scanned row agree.
    let book = MediaItem {
        id: 9,
        path: paths.epub.clone(),
        title: "Playwright Book".into(),
        kind: MediaKind::Book,
        book: Some(pharos_core::BookMeta {
            format: pharos_core::BookFormat::Epub,
            author: Some("Ada Lovelace".into()),
            publisher: Some("Pharos Press".into()),
            series_name: Some("Pharos Fixtures".into()),
            series_index: Some(1),
            isbn: Some("9780000000001".into()),
            page_count: None,
        }),
        ..Default::default()
    };
    let _ = stores.put(book).await;

    // 004-books — a real cbz (id 10) so books.spec.ts can drive comicsPlayer.
    // `page_count: Some(2)` is what the scanner's comic reader counts out of
    // this exact archive, so the seeded row and a scanned row agree.
    let comic = MediaItem {
        id: 10,
        path: paths.cbz.clone(),
        title: "Playwright Comic".into(),
        kind: MediaKind::Book,
        book: Some(pharos_core::BookMeta {
            format: pharos_core::BookFormat::Comic,
            author: Some("Grace Hopper".into()),
            publisher: Some("Pharos Press".into()),
            series_name: Some("Pharos Comics".into()),
            series_index: Some(1),
            isbn: None,
            page_count: Some(2),
        }),
        ..Default::default()
    };
    let _ = stores.put(comic).await;

    // 004-books — a real pdf (id 11) so books.spec.ts can drive pdfPlayer.
    let pdf = MediaItem {
        id: 11,
        path: paths.pdf.clone(),
        title: "Playwright Manual".into(),
        kind: MediaKind::Book,
        book: Some(pharos_core::BookMeta {
            format: pharos_core::BookFormat::Pdf,
            author: Some("Alan Turing".into()),
            publisher: None,
            series_name: None,
            series_index: None,
            isbn: None,
            page_count: Some(1),
        }),
        ..Default::default()
    };
    let _ = stores.put(pdf).await;
    Ok(())
}

/// 004-books — write a genuinely valid single-page `.pdf`, so the Playwright
/// spec drives real pdf.js rather than a stub.
///
/// Hand-assembled rather than built with a PDF crate: `pharos-server` has no
/// direct `lopdf` dependency and a seed fixture is not worth adding one for.
/// The file is small enough to be read here in full, which is the point — a
/// fixture whose contents are visible is a fixture you can reason about when
/// the reader that consumes it misbehaves.
///
/// It draws real TEXT, because a blank page renders to a blank canvas and a
/// blank canvas is indistinguishable from a failed render.
#[cfg(debug_assertions)]
async fn write_seed_pdf(path: &std::path::Path) -> Result<(), AppError> {
    let contents = b"BT /F1 24 Tf 20 100 Td (PHAROS PDF PAGE ONE) Tj ET\n";
    let objects: [Vec<u8>; 6] = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R \
           /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_vec(),
        format!(
            "<< /Length {} >>\nstream\n{}endstream",
            contents.len(),
            String::from_utf8_lossy(contents)
        )
        .into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Title (Playwright Manual) /Author (Alan Turing) \
           /Subject (A seeded fixture for the books E2E spec.) \
           /CreationDate (D:19360101000000Z) >>"
            .to_vec(),
    ];

    let mut out: Vec<u8> = b"%PDF-1.4\n".to_vec();
    // Byte offsets of each object, which is the entire reason this is written
    // by hand rather than by string concatenation: an xref table whose offsets
    // are wrong yields a file that opens in some readers and not others.
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }

    let startxref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    // The free-list head, then one 20-byte entry per object. The trailing space
    // matters: every entry is exactly 20 bytes including its EOL.
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 6 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            startxref
        )
        .as_bytes(),
    );

    tokio::fs::write(path, out).await.map_err(AppError::Io)?;
    Ok(())
}

/// Materialise the seed fixtures with ffmpeg. Ids 1–7 are copies of one 5 s
/// VP9/Opus single-track clip (the FOSS Playwright chromium decodes VP9, not
/// h264). Id 8 is a fresh encode with two Opus tracks (440 Hz / 880 Hz) and
/// two WebVTT subtitle tracks, muxed into Matroska so pharos probes 2 audio +
/// 2 subs.
/// 004-books — write a minimal but genuinely valid epub, so the Playwright spec
/// drives real epub.js rather than a stub.
///
/// Hand-built with `zip` because ffmpeg cannot produce one. Everything epub.js
/// needs is here and nothing else: the uncompressed `mimetype` first entry,
/// `META-INF/container.xml`, an OPF with metadata + manifest + spine, and TWO
/// XHTML chapters — two, because a single-page book cannot demonstrate a page
/// TURN, which is what SC-001 actually asks for.
#[cfg(debug_assertions)]
async fn write_seed_epub(path: &std::path::Path) -> Result<(), AppError> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    let path = path.to_path_buf();
    // Blocking zip writing on a blocking thread: this runs once at seed time.
    tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
        let f = std::fs::File::create(&path)?;
        let mut zw = zip::ZipWriter::new(f);

        // The epub spec requires `mimetype` first and STORED (uncompressed).
        // Readers that sniff the container check exactly this.
        zw.start_file(
            "mimetype",
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )
        .map_err(std::io::Error::other)?;
        zw.write_all(b"application/epub+zip")?;

        let entries: [(&str, &str); 5] = [
            (
                "META-INF/container.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#,
            ),
            (
                "OEBPS/content.opf",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
    <dc:title>Playwright Book</dc:title>
    <dc:creator opf:role="aut">Ada Lovelace</dc:creator>
    <dc:publisher>Pharos Press</dc:publisher>
    <dc:language>en</dc:language>
    <dc:date>1843-01-01</dc:date>
    <dc:description>A seeded fixture for the books E2E spec.</dc:description>
    <dc:identifier id="uid">9780000000001</dc:identifier>
    <meta name="calibre:series" content="Pharos Fixtures"/>
    <meta name="calibre:series_index" content="1"/>
  </metadata>
  <manifest>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#,
            ),
            (
                "OEBPS/toc.ncx",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <head><meta name="dtb:uid" content="9780000000001"/></head>
  <docTitle><text>Playwright Book</text></docTitle>
  <navMap>
    <navPoint id="np1" playOrder="1"><navLabel><text>Chapter One</text></navLabel><content src="ch1.xhtml"/></navPoint>
    <navPoint id="np2" playOrder="2"><navLabel><text>Chapter Two</text></navLabel><content src="ch2.xhtml"/></navPoint>
  </navMap>
</ncx>"#,
            ),
            (
                "OEBPS/ch1.xhtml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter One</title></head>
<body><h1>Chapter One</h1><p id="ch1-marker">PHAROS_CHAPTER_ONE</p></body></html>"#,
            ),
            (
                "OEBPS/ch2.xhtml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter Two</title></head>
<body><h1>Chapter Two</h1><p id="ch2-marker">PHAROS_CHAPTER_TWO</p></body></html>"#,
            ),
        ];
        for (name, body) in entries {
            zw.start_file(name, SimpleFileOptions::default())
                .map_err(std::io::Error::other)?;
            zw.write_all(body.as_bytes())?;
        }
        zw.finish().map_err(std::io::Error::other)?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?
    .map_err(AppError::Io)?;
    Ok(())
}

/// 004-books — write a genuinely valid `.cbz`, so the Playwright spec drives
/// real libarchive.js rather than a stub.
///
/// A cbz is just a zip of images in name order. The two pages are REAL PNGs
/// produced by ffmpeg — a hand-rolled byte blob would satisfy pharos's
/// extension check and then fail to decode in the browser, which is exactly the
/// silent shape this fixture exists to rule out.
///
/// They are deliberately different SIZES (64×64 and 128×32). The spec reads
/// `naturalWidth` to tell page one from page two, because a Swiper index
/// advances whether or not the image behind it decoded — asserting the index
/// alone would pass on two broken images.
#[cfg(debug_assertions)]
async fn write_seed_cbz(
    path: &std::path::Path,
    work_dir: &std::path::Path,
) -> Result<(), AppError> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    let page1 = work_dir.join("page01.png");
    let page2 = work_dir.join("page02.png");
    for (out, size, colour) in [(&page1, "64x64", "red"), (&page2, "128x32", "blue")] {
        run_ffmpeg(&[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={colour}:s={size}:d=1"),
            "-frames:v",
            "1",
            out.to_string_lossy().as_ref(),
        ])
        .await?;
    }

    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
        let f = std::fs::File::create(&path)?;
        let mut zw = zip::ZipWriter::new(f);

        // Tagged, so the scanner's ComicInfo path is exercised by the same
        // fixture the browser reads. `PageCount` is deliberately absent: the
        // archive is the authority on that.
        zw.start_file("ComicInfo.xml", SimpleFileOptions::default())
            .map_err(std::io::Error::other)?;
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<ComicInfo>
  <Title>Playwright Comic</Title>
  <Series>Pharos Comics</Series>
  <Number>1</Number>
  <Writer>Grace Hopper</Writer>
  <Publisher>Pharos Press</Publisher>
  <Summary>A seeded fixture for the books E2E spec.</Summary>
  <Year>1843</Year>
</ComicInfo>"#,
        )?;

        for (name, src) in [("page01.png", &page1), ("page02.png", &page2)] {
            let bytes = std::fs::read(src)?;
            zw.start_file(name, SimpleFileOptions::default())
                .map_err(std::io::Error::other)?;
            zw.write_all(&bytes)?;
        }
        zw.finish().map_err(std::io::Error::other)?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?
    .map_err(AppError::Io)?;
    Ok(())
}

#[cfg(debug_assertions)]
async fn generate_seed_fixtures(
    fixture_dir: &std::path::Path,
    target_dir: &std::path::Path,
) -> Result<SeedPaths, AppError> {
    tokio::fs::create_dir_all(fixture_dir)
        .await
        .map_err(AppError::Io)?;
    tokio::fs::create_dir_all(target_dir)
        .await
        .map_err(AppError::Io)?;

    let base = fixture_dir.join("fixture.webm");
    run_ffmpeg(&[
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=duration=120:size=320x240:rate=15",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=120",
        "-c:v",
        "libvpx-vp9",
        "-deadline",
        "realtime",
        "-cpu-used",
        "8",
        "-row-mt",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "libopus",
        "-shortest",
        base.to_string_lossy().as_ref(),
    ])
    .await?;

    // Copy the base into every single-track path (UNIQUE(path) needs distinct
    // files). Order: movie, movie2, episode_legacy, audio, s01e01..03, other show.
    let single_names = [
        "fixture-1.webm",
        "fixture-2.webm",
        "fixture-3.webm",
        "fixture-4.webm",
        "TV/Playwright Show/Season 01/Playwright Show - S01E01.webm",
        "TV/Playwright Show/Season 01/Playwright Show - S01E02.webm",
        "TV/Playwright Show/Season 01/Playwright Show - S01E03.webm",
        "TV/Another Show/Season 01/Another Show - S01E01.webm",
    ];
    let mut singles: Vec<std::path::PathBuf> = Vec::with_capacity(single_names.len());
    for name in single_names {
        let dst = target_dir.join(name);
        if let Some(dir) = dst.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(AppError::Io)?;
        }
        tokio::fs::copy(&base, &dst).await.map_err(AppError::Io)?;
        singles.push(dst);
    }

    // Multi-track clip: VP9 + two Opus tracks + two WebVTT subtitle tracks.
    let sub_a = fixture_dir.join("a.vtt");
    let sub_b = fixture_dir.join("b.vtt");
    tokio::fs::write(&sub_a, "WEBVTT\n\n00:00:00.000 --> 00:02:00.000\nTrack A\n")
        .await
        .map_err(AppError::Io)?;
    tokio::fs::write(&sub_b, "WEBVTT\n\n00:00:00.000 --> 00:02:00.000\nTrack B\n")
        .await
        .map_err(AppError::Io)?;
    let multitrack = target_dir.join("multitrack.mkv");
    run_ffmpeg(&[
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=duration=120:size=320x240:rate=15",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=120",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=880:duration=120",
        "-i",
        sub_a.to_string_lossy().as_ref(),
        "-i",
        sub_b.to_string_lossy().as_ref(),
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-map",
        "3:s",
        "-map",
        "4:s",
        "-c:v",
        "libvpx-vp9",
        "-deadline",
        "realtime",
        "-cpu-used",
        "8",
        "-row-mt",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "libopus",
        "-c:s",
        "webvtt",
        "-metadata:s:a:0",
        "language=eng",
        "-metadata:s:a:1",
        "language=jpn",
        "-metadata:s:s:0",
        "language=eng",
        "-metadata:s:s:1",
        "language=jpn",
        multitrack.to_string_lossy().as_ref(),
    ])
    .await?;

    let epub = target_dir.join("Playwright Book.epub");
    write_seed_epub(&epub).await?;

    let cbz = target_dir.join("Playwright Comic.cbz");
    write_seed_cbz(&cbz, fixture_dir).await?;

    let pdf = target_dir.join("Playwright Manual.pdf");
    write_seed_pdf(&pdf).await?;

    Ok(SeedPaths {
        movie: singles[0].clone(),
        movie2: singles[1].clone(),
        episode_legacy: singles[2].clone(),
        audio: singles[3].clone(),
        series_eps: [singles[4].clone(), singles[5].clone(), singles[6].clone()],
        other_show_ep: singles[7].clone(),
        multitrack,
        epub,
        cbz,
        pdf,
    })
}

/// Run ffmpeg with the given args, mapping a non-zero exit to an error.
#[cfg(debug_assertions)]
async fn run_ffmpeg(args: &[&str]) -> Result<(), AppError> {
    let status = tokio::process::Command::new("ffmpeg")
        .args(args)
        .status()
        .await
        .map_err(AppError::Io)?;
    if !status.success() {
        return Err(AppError::Io(std::io::Error::other(
            "ffmpeg fixture generation failed",
        )));
    }
    Ok(())
}

/// Probe the multitrack seed clip (id 8) with the same Prober the scanner
/// uses, and rewrite its row with the real stream list so PlaybackInfo
/// advertises the 2 audio + 2 subtitle tracks. Uses the libav prober on the
/// `ffmpeg-lib` build (the transcode-worker sibling the recipe builds), else
/// the ffprobe spawn prober — self-consistent stream indices, so an audio
/// swap maps to the right source stream.
#[cfg(debug_assertions)]
async fn seed_probe_multitrack(stores: &Stores, path: &std::path::Path) -> Result<(), AppError> {
    use pharos_core::{MediaItem, MediaKind, MediaStore, Prober};

    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    let prober = pharos_scanner::LibavProber::with_discovered_bin();
    #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
    let prober = pharos_scanner::FfmpegProber::new();

    let info = prober.probe(path).await?;
    stores
        .put(MediaItem {
            id: 8,
            path: path.to_path_buf(),
            title: "Playwright Multitrack".into(),
            kind: MediaKind::Movie,
            probe: info.probe,
            ..Default::default()
        })
        .await?;
    Ok(())
}

/// V211: a CLI-set password must be non-empty, as the API requires.
fn require_password(password: &str) -> Result<(), AppError> {
    if password.is_empty() {
        return Err(AppError::Usage(
            "a password is required: pass --password or set PHAROS_ADMIN_PASSWORD",
        ));
    }
    Ok(())
}

/// Bootstrap a user (the supported way to create the first admin on a
/// fresh deployment). Idempotent — a name collision is reported and left
/// as-is. Password comes from the CLI arg / `PHAROS_ADMIN_PASSWORD` env
/// (see `cli::AdminOp::CreateUser`).
async fn create_user(
    cfg: &Config,
    name: &str,
    password: &str,
    admin: bool,
) -> Result<(), AppError> {
    use pharos_core::SecretString;
    use pharos_server::auth::{BuiltinAuth, CreateUserOutcome};

    require_password(password)?;
    let stores = Stores::connect_with(&cfg.database.url, cfg.database.pool()).await?;
    let auth = BuiltinAuth::new(stores.clone());

    let outcome = auth
        .create_user(name, &SecretString::new(password.to_string()), admin)
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?;

    // The same `[user_defaults]` the API path applies — a user bootstrapped
    // from the CLI must not start on different preferences from one created
    // in the dashboard. Only for an account this call actually created.
    if matches!(outcome, CreateUserOutcome::Created) {
        use pharos_core::UserStore;
        if let Ok(rec) = stores.lookup_by_name(name).await {
            pharos_server::api::jellyfin::user_prefs::seed_default_configuration(
                &stores,
                &cfg.user_defaults,
                rec.id,
            )
            .await;
        }
    }

    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match outcome {
        CreateUserOutcome::Created => {
            let role = if admin { " (admin)" } else { "" };
            writeln!(lock, "created user '{name}'{role}")?;
        }
        CreateUserOutcome::AlreadyExists => {
            writeln!(lock, "user '{name}' already exists; leaving as-is")?;
        }
    }
    Ok(())
}

/// Reset an existing user's password (recovery path — see
/// `cli::AdminOp::ResetPassword`). Writes the store directly (Argon2id hash +
/// atomic `set_password`), so it works even when every admin is locked out.
async fn reset_password(cfg: &Config, name: &str, password: &str) -> Result<(), AppError> {
    use pharos_core::{SecretString, UserStore};
    use pharos_server::auth::BuiltinAuth;

    require_password(password)?;
    let stores = Stores::connect_with(&cfg.database.url, cfg.database.pool()).await?;
    let auth = BuiltinAuth::new(stores.clone());

    let record = stores
        .lookup_by_name(name)
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(format!("look up user '{name}': {e}"))))?;
    let hash = auth
        .hash_password_off_worker(&SecretString::new(password.to_string()))
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?;
    stores
        .set_password(record.id, hash)
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?;

    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    writeln!(lock, "reset password for user '{name}'")?;
    Ok(())
}

/// Re-enable a user and zero their failed-login count (recovery path, see
/// `cli::AdminOp::EnableUser`): the way back when the lockout disabled the
/// last administrator (V577). Writes the store directly.
async fn enable_user(cfg: &Config, name: &str) -> Result<(), AppError> {
    use pharos_server::auth::{BuiltinAuth, EnableUserOutcome};

    let stores = Stores::connect_with(&cfg.database.url, cfg.database.pool()).await?;
    let auth = BuiltinAuth::new(stores.clone());
    let outcome = auth
        .enable_user(name)
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(format!("enable user '{name}': {e}"))))?;

    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match outcome {
        EnableUserOutcome::Enabled => {
            writeln!(lock, "enabled user '{name}'; failed-login count reset")?;
        }
        EnableUserOutcome::AlreadyEnabled => {
            writeln!(
                lock,
                "user '{name}' was already enabled; failed-login count reset"
            )?;
        }
    }
    Ok(())
}

/// One-shot cutover: copy every domain table from the currently-configured
/// SQLite store into `to` (a Postgres URL), then report per-table row
/// counts. `to`'s schema is created automatically (`PostgresStore::connect`
/// runs the postgres migrations), but the target must be an EMPTY database
/// — the copy inserts into every table, so a pre-populated target would
/// collide (see `cli::AdminOp::DbMigrate`).
#[cfg(feature = "postgres")]
async fn db_migrate(cfg: &Config, to: &str) -> Result<(), AppError> {
    use pharos_store_sqlx::{
        migrate::migrate_sqlite_to_postgres, postgres::PostgresStore, sqlite::SqliteStore,
    };

    if cfg.database.url.starts_with("postgres://") || cfg.database.url.starts_with("postgresql://")
    {
        return Err(AppError::Io(std::io::Error::other(format!(
            "db-migrate source must be the SQLite store, but [database].url is already \
             postgres: '{}'",
            cfg.database.url
        ))));
    }

    let src = SqliteStore::connect(&cfg.database.url).await?;
    let dst = PostgresStore::connect(to).await?;

    let report = migrate_sqlite_to_postgres(&src, &dst)
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(format!("migration failed: {e}"))))?;

    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let mut total = 0u64;
    for (table, rows) in &report.tables {
        writeln!(lock, "{table}: {rows} rows")?;
        total += rows;
    }
    writeln!(
        lock,
        "migration complete: {total} rows across {} tables",
        report.tables.len()
    )?;
    Ok(())
}

/// Like `seed_playwright_user` but stops after creating the user.
/// Used by dev-stack's CC-test-media flow where the media files are
/// populated by a separate one-shot container + `pharos scan`
/// registers them.
#[cfg(debug_assertions)]
async fn create_playwright_user(cfg: &Config) -> Result<(), AppError> {
    use pharos_core::{SecretString, UserId, UserPolicy, UserRecord, UserStore};
    use pharos_server::auth::BuiltinAuth;

    let stores = Stores::connect_with(&cfg.database.url, cfg.database.pool()).await?;
    let auth = BuiltinAuth::new(stores.clone());

    let hash = auth
        .hash_password_off_worker(&SecretString::new("playwright-test-pw"))
        .await
        .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?;
    let user = UserRecord {
        id: UserId::new(),
        name: "playwright".into(),
        password_hash: hash,
        policy: UserPolicy {
            admin: true,
            ..Default::default()
        },
    };
    match stores.create(user).await {
        Ok(()) => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            writeln!(
                lock,
                "created user 'playwright' (admin) password='playwright-test-pw'"
            )?;
        }
        Err(pharos_core::AuthError::Conflict) => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            writeln!(lock, "user 'playwright' already exists; leaving as-is")?;
        }
        Err(e) => return Err(AppError::Io(std::io::Error::other(e.to_string()))),
    }
    Ok(())
}

/// Build the load-balancing transcode scheduler. Returns `None` (so the
/// caller falls back to the inline ffmpeg path) when the worker binary
/// can't be brought up — validated by spawning one probe worker + reading
/// its handshake before committing.
async fn build_transcode_scheduler(
    detected: &[pharos_transcode::HwAccel],
    hw_session_cap: usize,
    probe_caps: bool,
    // 006 phase 2b's kill switch, straight from `[server]`. False returns
    // speculative work to shed-not-queue without touching the interactive
    // queue — see `SchedConfig::queue_background`.
    queue_background: bool,
    // `[server] transcode_vaapi_gpu_resident`: see `SchedConfig::vaapi_gpu_resident`.
    vaapi_gpu_resident: bool,
    // How much per-segment timing the workers collect.
    stage_timing: pharos_transcode::stage_timing::StageTimingMode,
    // Where the probe result is persisted — the transcode cache directory, so
    // the measurement that decided a placement ages out with the segments that
    // placement produced. `None` disables persistence (no cache dir
    // configured), which costs a re-probe every boot and lets two boots
    // disagree; see the WARN this raises.
    probe_store_dir: Option<std::path::PathBuf>,
) -> Option<(
    pharos_transcode::scheduler::TranscodeScheduler,
    Vec<(pharos_transcode::HwAccel, pharos_transcode::VideoCodec)>,
    // Total trial-confirmed HARDWARE encode-session budget (sum of every
    // hw device's probed concurrent-session cap; 0 when CPU-only). The
    // segment prefetch depth scales on this — a GPU that sustains N
    // sessions at several× realtime can safely warm a deeper buffer than
    // the CPU thread budget would ever allow.
    usize,
    // Digest of the device table's placement-relevant state — the
    // `(device id, weight)` pairs `DeviceTable::rendition_device` bands on.
    // The HLS cache generation is composed from it, so a probe that measures a
    // different capacity than the last boot invalidates the segments the
    // previous placement produced AND changes the `g=` in every client URL.
    u64,
)> {
    use pharos_transcode::device::{default_cpu_permits, enumerate, DeviceTable};
    use pharos_transcode::probe::{
        probe_decodable_codecs, probe_device_caps, probe_encodable_codecs, probe_encode_rate,
        ProbeConfig,
    };
    use pharos_transcode::protocol::{DeviceId, WorkerId};
    use pharos_transcode::rate_store::{ProbedCapacity, RateStore};
    use pharos_transcode::scheduler::{SchedConfig, TranscodeScheduler, WorkerSpawner};
    use pharos_transcode::worker::ProcSpawner;

    // Confirm a worker spawns + handshakes before wiring the scheduler.
    // The probe worker is dropped (killed) immediately, so it runs no job and
    // the default stage-timing mode is irrelevant here.
    let probe = ProcSpawner::new();
    if let Err(e) = probe.spawn(WorkerId(0)).await {
        tracing::warn!(error = %e, worker = %probe.worker_bin().display(), "transcode worker probe failed");
        return None;
    }

    let devices = enumerate(detected);
    let caps: Vec<(DeviceId, usize)> = if probe_caps && !devices.is_empty() {
        // Learn real session caps via a trial encode per device. A device the
        // probe COULDN'T encode on (cap 0 → omitted from `probed.caps`) is a
        // PHANTOM: ffmpeg lists h264_nvenc/vaapi as compiled-in even with no
        // usable GPU (no libcuda / no VA render node), and routing real jobs to
        // it just fails + retries on CPU — wasted work + latency. So EXCLUDE
        // unconfirmed devices rather than falling back to a guessed cap. No
        // working GPU ⇒ CPU-only; add a GPU later ⇒ the trial passes and it's
        // picked up automatically.
        let probed = probe_device_caps(&devices, &ProbeConfig::default()).await;
        let caps: Vec<(DeviceId, usize)> = devices
            .iter()
            .filter_map(|d| {
                probed
                    .caps
                    .iter()
                    .find(|(pd, _)| pd == d)
                    .map(|(_, c)| (*d, *c))
            })
            .collect();
        for d in &devices {
            if caps.iter().any(|(cd, _)| cd == d) {
                let c = caps
                    .iter()
                    .find(|(cd, _)| cd == d)
                    .map(|(_, c)| *c)
                    .unwrap_or(0);
                tracing::info!(device = %d, sessions = c, "hardware encoder confirmed by trial encode");
            } else {
                tracing::warn!(device = %d, "hardware encoder detected but trial encode FAILED (no usable GPU?) — excluded; transcodes stay on CPU");
            }
        }
        caps
    } else {
        devices
            .into_iter()
            .map(|d| (d, hw_session_cap.max(1)))
            .collect()
    };
    // For each trial-confirmed device (phantom GPUs already excluded from
    // `caps`), probe WHICH video codecs it can ACTUALLY hardware-encode — a real
    // trial encode per codec, so the capability report is per-codec accurate (a
    // Pascal NVENC confirms h264/hevc but not av1, even though the family names
    // `av1_nvenc`). Feeds ServerEncodeCapabilities so the negotiator only ever
    // targets a hardware codec a real encode proved.
    let probe_timeout = ProbeConfig::default().per_attempt_timeout;
    let mut hw_codecs: Vec<(pharos_transcode::HwAccel, pharos_transcode::VideoCodec)> = Vec::new();
    for (d, _) in &caps {
        if let DeviceId::Hw { accel, .. } = d {
            for codec in probe_encodable_codecs(*d, probe_timeout).await {
                if !hw_codecs.contains(&(*accel, codec)) {
                    hw_codecs.push((*accel, codec));
                    tracing::info!(device = %d, ?codec, "hardware codec confirmed by trial encode");
                }
            }
        }
    }
    // Everything that will get a slot, CPU included. The CPU's rate is one of
    // the measurements the reference `min` is taken over, so it has to be in
    // the set that is probed and stored — leaving it out would key the store on
    // a different set than the one being weighted.
    //
    // Each row carries WHERE its capacity came from, because that decides
    // whether `RateStore` may ratchet it. Only the trial-encode ramp above is a
    // measurement; `hw_session_cap` is an operator's configured number and
    // `default_cpu_permits()` is arithmetic over the core count, and holding a
    // stale larger value against either would silently ignore an operator
    // throttling a GPU or a down-sized VM (see `rate_store`'s module docs).
    let mut to_weigh: Vec<ProbedCapacity> = caps
        .iter()
        .map(|&(d, c)| {
            if probe_caps {
                ProbedCapacity::measured(d, c)
            } else {
                ProbedCapacity::declared(d, c)
            }
        })
        .collect();
    to_weigh.push(ProbedCapacity::declared(
        DeviceId::Cpu,
        default_cpu_permits(),
    ));

    // Measure every confirmed device plus software on the SAME synthetic clip,
    // so placement can weigh them against each other rather than treating a
    // weak accelerator and a many-core software encoder as interchangeable.
    // Runs on the boot pass that already trials every device.
    //
    // Through `RateStore`, which is what makes the answer STABLE: it persists
    // the probe result beside the segment cache and reconciles this boot's
    // measurement against it, so unchanged hardware weighs identically to last
    // boot and does not re-probe at all. That matters because the HLS cache
    // generation is composed from the placement digest — any weight that moves
    // wipes the segment cache and invalidates every client's `immutable` init.
    // Without the store, `probe_device_caps`'s documented under-reporting on a
    // loaded box would do exactly that on a restart during playback.
    let resolved = match probe_store_dir {
        Some(dir) => {
            let store = RateStore::new(&dir);
            tracing::info!(
                path = %store.path().display(),
                "reconciling the device probe against its persisted result; delete \
                 this file to force a full re-probe"
            );
            store
                .resolve(&to_weigh, |d| probe_encode_rate(d, probe_timeout))
                .await
        }
        None => {
            // No transcode cache dir means nowhere to persist. Degrade to
            // probing every boot and SAY SO: the rates are still measured and
            // the weighting still works, but two boots can now disagree, and
            // a disagreement re-places renditions.
            tracing::warn!(
                "no transcode cache directory, so the device probe cannot be \
                 persisted — every boot re-probes, and a probe that measures \
                 differently will re-place renditions and change the HLS cache \
                 generation"
            );
            let mut out = Vec::with_capacity(to_weigh.len());
            for &ProbedCapacity {
                device, capacity, ..
            } in &to_weigh
            {
                let rate = probe_encode_rate(device, probe_timeout).await;
                if rate.is_none() {
                    tracing::warn!(
                        device = %device,
                        "encode rate NOT measurable — this device weighs its capacity \
                         alone, and it drops out of the reference minimum, which \
                         shifts every other device's weight"
                    );
                }
                out.push(pharos_transcode::rate_store::DeviceProbe {
                    device,
                    capacity,
                    rate,
                });
            }
            // The same coverage gauges the stored path publishes. Their own
            // argument demands it: absent, they are indistinguishable from a
            // server that never got as far as probing — and this is the shape
            // most likely to have an unstable measurement, since it re-probes
            // on every boot. Nothing is suppressed here; there is no store to
            // suppress against.
            pharos_transcode::rate_store::publish_probe_coverage(&out, &[]);
            out
        }
    };

    // Split back out: hardware devices become the weighted `caps` rows, and the
    // CPU's own measurement is the `cpu_rate` the reference is taken against.
    let hw_rated: Vec<(DeviceId, usize, Option<f64>)> = resolved
        .iter()
        .filter(|d| matches!(d.device, DeviceId::Hw { .. }))
        .map(|d| (d.device, d.capacity, d.rate))
        .collect();
    let cpu = resolved
        .iter()
        .find(|d| matches!(d.device, DeviceId::Cpu))
        .copied();
    let cpu_permits = cpu.map_or_else(default_cpu_permits, |d| d.capacity);
    let mut table =
        DeviceTable::from_probe_weighted(&hw_rated, cpu_permits, cpu.and_then(|d| d.rate));
    // Ask each confirmed device which SOURCE codecs it can actually DECODE, by
    // trial decode — the mirror of the encode trial above, and needed for the
    // same reason. `-hwaccel` was emitted for every job on a hardware device,
    // chosen from the device alone and never from the source, so on 2026-08-01
    // a 10-bit AV1 file reached a GTX 1070 whose Pascal silicon has no AV1
    // decode block, failed every frame, and (before the classification split)
    // cooled the whole card and took 453 unrelated client segments with it.
    //
    // Runs unconditionally, not under `probe_caps`: an unprobed device keeps
    // the old offload-everything behaviour, which is exactly the behaviour that
    // caused the incident. The result is recorded even when EMPTY — that is a
    // real answer meaning "decode nothing here in hardware", and it must not be
    // confused with never having asked.
    for (d, _) in &caps {
        if !matches!(d, DeviceId::Hw { .. }) {
            continue;
        }
        let decodable = probe_decodable_codecs(*d, probe_timeout).await;
        // Logged with the REJECTED set beside the confirmed one. A device that
        // decodes nothing and a device that was never probed produce the same
        // silence otherwise, and the difference between them is whether GPU
        // decode is off by measurement or by accident.
        let rejected: Vec<&str> = pharos_transcode::SourceCodec::ALL
            .iter()
            .filter(|c| !decodable.contains(c))
            .map(|c| c.label())
            .collect();
        tracing::info!(
            device = %d,
            decodes = ?decodable.iter().map(|c| c.label()).collect::<Vec<_>>(),
            cannot_decode = ?rejected,
            "hardware DECODE capability confirmed by trial decode; sources \
             outside the confirmed set decode in software on this device"
        );
        table.set_decodable(*d, &decodable);
    }
    // ADR-0072: which VAAPI devices can tonemap HDR on the GPU. Trialled with
    // the route's own argv, so a missing Vulkan ICD, an ffmpeg without
    // libplacebo or a driver without Vulkan HEVC decode each read as
    // "incapable" and HDR jobs stay on the CPU chain. Concurrent, like the
    // other boot probes: each trial may take its whole timeout, and boot waits
    // for the slowest device rather than the sum.
    let tonemap_trials = caps
        .iter()
        .map(|(d, _)| *d)
        .filter(|d| {
            matches!(
                d,
                DeviceId::Hw {
                    accel: pharos_transcode::HwAccel::Vaapi,
                    ..
                }
            )
        })
        .map(|d| async move {
            let verdict = pharos_transcode::probe::probe_gpu_tonemap(
                d,
                pharos_transcode::probe::GPU_TONEMAP_TRIAL_TIMEOUT,
            )
            .await;
            (d, verdict)
        });
    for (d, verdict) in futures_util::future::join_all(tonemap_trials).await {
        table.set_gpu_tonemap(d, verdict);
    }
    // Read BEFORE the table is moved into the scheduler. This is the whole
    // placement input, digested — see `DeviceTable::placement_fingerprint`.
    let placement_fingerprint = table.placement_fingerprint();
    // Sum the session caps of the HARDWARE devices only (phantom GPUs are
    // already excluded from `caps`). This is the concurrency the encoder fleet
    // can actually sustain — the prefetch buffer scales on it. Taken from the
    // RECONCILED capacities, not the raw probe, so the prefetch depth does not
    // drift on a loaded boot while the weights hold still.
    let hw_session_budget: usize = hw_rated.iter().map(|&(_, c, _)| c).sum();
    // One line per device carrying the decision's INPUTS beside its verdict.
    // The summary below digests the weights; only this says why a device got
    // the weight it did, which is the difference between "the GPU is taking a
    // sixteenth of the renditions" and knowing whether that is the measurement
    // or the arithmetic.
    for slot in table.slots() {
        let rate = resolved
            .iter()
            .find(|d| d.device == slot.id)
            .and_then(|d| d.rate);
        tracing::info!(
            device = %slot.id,
            capacity = slot.capacity,
            weight = slot.weight(),
            rate_fps = rate,
            rate_measured = rate.is_some(),
            "device weighted for rendition placement"
        );
    }
    tracing::info!(
        devices = caps.len(),
        cpu_permits,
        hw_session_budget,
        placement_fingerprint = format!("{placement_fingerprint:016x}"),
        // The digest's own inputs, so "why did my cache wipe" is answerable
        // from the boot log without a rebuild: compare these two lines across
        // restarts and the drifted device is named.
        placement_inputs = ?table
            .slots()
            .iter()
            .map(|s| (s.id.to_string(), s.weight()))
            .collect::<Vec<_>>(),
        "transcode scheduler device table built"
    );
    Some((
        TranscodeScheduler::spawn(
            table,
            std::sync::Arc::new(ProcSpawner::new().with_stage_timing(stage_timing)),
            SchedConfig {
                queue_background,
                vaapi_gpu_resident,
                ..SchedConfig::default()
            },
        ),
        hw_codecs,
        hw_session_budget,
        placement_fingerprint,
    ))
}

/// Resolve when the process is asked to shut down: SIGTERM (k8s pod
/// termination) or SIGINT (Ctrl-C in dev). On non-unix, Ctrl-C only.
async fn await_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        // If a stream fails to install, fall back to never-resolving so the
        // other signal still drives shutdown (rather than exiting the task).
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "SIGTERM handler install failed");
                std::future::pending::<()>().await;
                return;
            }
        };
        let mut int = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "SIGINT handler install failed");
                std::future::pending::<()>().await;
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// How long shutdown waits for the drain to let this replica's play
/// session leases go (B1490).
#[cfg(unix)]
const LEASE_DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

async fn serve(cfg: Config) -> Result<(), AppError> {
    // SEC — never log the DSN verbatim: it carries the postgres password, and
    // a log line outlives the pod (Loki keeps it, kubectl logs does not).
    tracing::info!(
        bind = %cfg.server.bind,
        db = %pharos_server::config::redact_dsn(&cfg.database.url),
        "starting pharos"
    );

    obs::register_static_series();

    let stores = Stores::connect_with(&cfg.database.url, cfg.database.pool()).await?;
    // LIB-C1 — reconcile the typed `libraries` table from config (one row
    // per configured root/typed-library, with its kind + stable wire id),
    // then backfill `media_items.library_id` by path-prefix so the
    // /Items?ParentId=<library id> pivot resolves via an indexed join.
    let libraries = reconcile_libraries(&stores, &cfg).await?;
    let scan_roots = cfg.media.scan_roots();
    let mut state = AppState::load(stores, cfg.server.name.clone())
        .await?
        .with_media_roots(scan_roots.clone())
        .with_libraries(libraries)
        // T11 — the manual Identify endpoints build a one-off TMDB/TVDB
        // enricher on demand; mirrors the keys the T9 backfill spawn below
        // already reads off `cfg`.
        .with_metadata_provider_keys(cfg.tmdb.api_key.clone(), cfg.tvdb.api_key.clone())
        .with_metadata_config(cfg.metadata.clone())
        .with_cast_runtime(pharos_server::cast_service::CastRuntime::start(
            &cfg.cast.tvs,
        ));
    // T68 — resolve the parental-rating score table (config override, else the
    // built-in US default) backing per-user MaxParentalRating enforcement.
    state.parental_ratings =
        pharos_server::parental::ParentalRatingMap::from_config(&cfg.parental.ratings);
    if let (None, Some(shadow)) = (&cfg.lyrics.aligner_url, &cfg.lyrics.aligner_shadow_url) {
        tracing::warn!(
            shadow_url = %shadow,
            "lyrics: aligner_shadow_url is set without aligner_url; no song is sent to it"
        );
    }
    if cfg.lyrics.online || cfg.lyrics.aligner_url.is_some() {
        // Same "explicit dir, else a sibling of an existing cache dir" rule
        // the subtitle and book caches use (B361).
        let cache_dir = cfg.lyrics.cache_dir.clone().or_else(|| {
            // The first of them that has a parent: a cache at a filesystem
            // root has no sibling, so the next one is tried.
            [
                cfg.server.transcode_cache_dir.as_ref(),
                cfg.server.image_cache_dir.as_ref(),
            ]
            .into_iter()
            .flatten()
            .find_map(|d| d.parent().map(|p| p.join("lyrics")))
        });
        let mut finder = if cfg.lyrics.online {
            tracing::info!(
                provider = "lrclib",
                cache_dir = cache_dir.as_ref().map(|d| d.display().to_string()),
                "lyrics: online lookup on"
            );
            pharos_server::services::lyrics::LyricsFinder::with_online(std::sync::Arc::new(
                pharos_server::services::lyrics::lrclib::LrcLib::new(),
            ))
        } else {
            pharos_server::services::lyrics::LyricsFinder::default()
        };
        if let Some(dir) = cache_dir.as_ref() {
            finder = finder.with_cache(dir.clone());
        }
        if let Some(url) = &cfg.lyrics.aligner_url {
            let media_root = cfg
                .lyrics
                .aligner_media_root
                .clone()
                .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/pharos/media"));
            let shadow_url = cfg.lyrics.aligner_shadow_url.clone();
            tracing::info!(
                url = %url,
                shadow_url = shadow_url.as_deref().unwrap_or("none"),
                media_root = %media_root.display(),
                "lyrics: alignment on"
            );
            let aligner = pharos_server::services::lyrics::align::Aligner::start(
                url.clone(),
                shadow_url,
                media_root,
                cache_dir,
            );
            finder = finder.with_aligner(aligner);
        }
        state = state.with_lyrics(finder);
    }
    // P48 — one resident libav worker pool shared by the image + trickplay
    // caches (and the scanner prober) in the `ffmpeg-lib` build. Tiny ops
    // run in-process in crash-isolated workers; the fork/exec is amortised.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    let libav_pool = pharos_transcode::worker::LibavWorkerPool::with_discovered_bin();
    state.image_tags_enforced = cfg.server.image_tags_enforced;
    // Spec 041 — the copy surface reads on a pool of its own, so a playback's
    // segment never waits behind a trickplay or subtitle sweep.
    #[cfg(unix)]
    if cfg.server.hls_copy_surface {
        let bin = pharos_transcode::worker::ProcSpawner::new()
            .worker_bin()
            .to_path_buf();
        let pool = pharos_transcode::worker::LibavWorkerPool::new(
            bin,
            pharos_server::copy_surface::COPY_POOL_WORKERS,
        )
        .with_idle_timeout(Some(
            pharos_transcode::worker::libav_pool::DEFAULT_IDLE_TIMEOUT,
        ));
        match pharos_server::copy_surface::CopySurface::new(pool, &std::env::temp_dir()) {
            Ok(surface) => state.copy_surface = Some(std::sync::Arc::new(surface)),
            Err(error) => tracing::error!(
                %error,
                dir = %std::env::temp_dir().display(),
                "h264 copy surface off: scratch directory not created"
            ),
        }
    }
    tracing::info!(
        enabled = state.copy_surface.is_some(),
        "h264 copy surface (spec 041)"
    );
    tracing::info!(
        enforced = state.image_tags_enforced,
        "image tag check for anonymous image requests (ADR-0073)"
    );
    if let Some(cache_dir) = cfg.server.image_cache_dir.clone() {
        // B1375 — cast portraits are kept beside the artwork, so a title page
        // asks the provider for each face once, not on every view.
        state = state.with_portrait_source(std::sync::Arc::new(
            pharos_server::portrait::DiskPortraits::new(
                cache_dir.join("portraits"),
                std::sync::Arc::new(pharos_server::portrait::HttpPortraits::new()),
            ),
        ));
        let image_cache =
            ImageCache::new(cache_dir).with_seek_seconds(cfg.server.image_seek_seconds);
        #[cfg(all(unix, feature = "ffmpeg-lib"))]
        let image_cache = image_cache.with_pool(libav_pool.clone());
        state = state.with_image_cache(image_cache);
    }
    // P14 — resolve `auto` against the live `ffmpeg -hwaccels` output
    // once. Logs the chosen encoder so admins see what's wired.
    let detected = pharos_transcode::hwaccel::detect_available("ffmpeg").await;
    let accel = cfg.server.hwaccel.resolve_auto(&detected);
    tracing::info!(?accel, ?detected, "hardware encoder resolved");
    // Bring up the load-balancing transcode scheduler (multi-GPU +
    // all-CPU, crash-isolated workers) once, shared by the HLS cache
    // (segment path) + the live/uncached path on AppState. Falls back to
    // inline ffmpeg when disabled or when the worker can't be brought up.
    let (transcode_scheduler, confirmed_hw, hw_session_budget, placement_fingerprint) =
        if cfg.server.transcode_hw_session_cap > 0 {
            match build_transcode_scheduler(
                &detected,
                cfg.server.transcode_hw_session_cap,
                cfg.server.transcode_probe_caps,
                cfg.server.transcode_queue_background,
                cfg.server.transcode_vaapi_gpu_resident,
                cfg.server.transcode_stage_timing,
                cfg.server.transcode_cache_dir.clone(),
            )
            .await
            {
                Some((sched, hw, budget, fingerprint)) => {
                    tracing::info!("transcode scheduler enabled (load-balanced workers)");
                    (Some(sched), hw, budget, Some(fingerprint))
                }
                None => {
                    tracing::warn!("transcode worker unavailable; using the inline ffmpeg path");
                    (None, Vec::new(), 0, None)
                }
            }
        } else {
            (None, Vec::new(), 0, None)
        };
    // Fix the HLS cache generation from the placement rule BEFORE the cache
    // reconciles against it and before any playlist hands a client a `g=`.
    // Without a device table there is no placement to digest, so the bare
    // version stands (see `pharos_cache::compose_generation`).
    if let Some(fingerprint) = placement_fingerprint {
        pharos_cache::install_placement_fingerprint(fingerprint);
    }
    tracing::info!(
        generation = %pharos_cache::generation(),
        base_version = pharos_cache::HLS_GEN_VERSION,
        placement_fingerprint = placement_fingerprint
            .map(|f| format!("{f:016x}"))
            .unwrap_or_else(|| "<no device table>".into()),
        "HLS cache generation fixed for this process"
    );
    if let Some(sched) = transcode_scheduler.as_ref() {
        state = state.with_transcode_scheduler(sched.clone());
    }
    // 008 — URL-backed sources. Off by default; when on, one resolver is shared
    // by every playback so a memoised locator is reused across renditions and
    // segments rather than re-resolved per request.
    if cfg.remote.enabled {
        let resolver = pharos_server::remote::RemoteResolver::new(
            cfg.remote.ytdlp_bin.clone(),
            std::time::Duration::from_secs(60),
        );
        tracing::info!(
            ytdlp = %cfg.remote.ytdlp_bin,
            resolve_ttl_secs = cfg.remote.resolve_ttl_secs,
            "URL-backed sources enabled",
        );
        // The byte-range cache is built FIRST, because the resolver needs it:
        // a re-resolution strands the bytes held under the previous locator,
        // and the resolver is the only place that sees the old value being
        // displaced. Its failure to start is not fatal — a remote item still
        // plays, every segment just reaches the CDN itself, which is the
        // pre-cache behaviour rather than a broken one — and a resolver with no
        // cache has nothing to evict, which is what `None` says.
        let cache_dir = cfg
            .remote
            .cache_dir
            .clone()
            .or_else(|| {
                cfg.server
                    .transcode_cache_dir
                    .as_ref()
                    .map(|d| d.join("remote-sources"))
            })
            .unwrap_or_else(|| std::env::temp_dir().join("pharos-remote-sources"));
        let net_gate = pharos_server::bg_io::NetworkGate::new(4);
        let source_cache = std::sync::Arc::new(
            pharos_server::remote::source_cache::SourceCache::new(
                &cache_dir,
                net_gate,
                cfg.remote.cache_max_bytes,
            )
            .await,
        );
        let evict_into = match pharos_server::remote::source_cache::server::spawn(
            source_cache.clone(),
        ) {
            Ok(port) => {
                tracing::info!(path = %cache_dir.display(), port, "remote source range cache ready");
                state = state.with_remote_cache(source_cache.clone(), port);
                Some(source_cache)
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "could not start the remote source cache listener; sources will be read directly",
                );
                None
            }
        };
        state = state.with_remote_resolver(std::sync::Arc::new(
            pharos_server::remote::ResolverCache::new(
                resolver,
                std::time::Duration::from_secs(cfg.remote.resolve_ttl_secs),
                evict_into,
            )
            .with_allowed_private_hosts(cfg.remote.allow_private_hosts.clone()),
        ));
    }
    state = state.with_hw_encode_session_budget(hw_session_budget);
    // What THIS server can actually encode = trial-confirmed hardware families
    // (empty when there's no usable GPU / the scheduler is off) + the software
    // encoders in this ffmpeg build. The negotiator targets the best codec in
    // (client-decodable ∩ server-encodable), hardware-preferred.
    let encode_caps = pharos_transcode::ServerEncodeCapabilities::from_confirmed(
        &confirmed_hw,
        &pharos_transcode::capability::detect_encoders("ffmpeg").await,
    );
    tracing::info!(
        video = ?encode_caps.video,
        "server encode capabilities resolved"
    );
    state = state.with_encode_capabilities(std::sync::Arc::new(encode_caps));
    if let Some(cache_dir) = cfg.server.transcode_cache_dir.clone() {
        let mut hls = HlsSegmentCache::new(cache_dir, cfg.server.transcode_cache_max_bytes)
            .with_hwaccel(accel);
        if let Some(sched) = transcode_scheduler.as_ref() {
            hls = hls.with_scheduler(sched.clone());
        }
        state = state.with_hls_cache(hls);
    }
    // P5 — subtitle cache, always on. Pure in-process; the only
    // tunables are bytes + entry cap. Disabled by setting both to 0.
    if cfg.server.subtitle_cache_max_bytes > 0 && cfg.server.subtitle_cache_max_entries > 0 {
        let mut sub_cache = SubtitleCache::new(
            cfg.server.subtitle_cache_max_bytes,
            cfg.server.subtitle_cache_max_entries,
        );
        // Persist under the cache PVC so a subtitle's whole-file demux is a
        // once-ever cost, not re-paid on every restart. Use the explicit dir if
        // set, else a `subtitles` sibling of an existing cache dir.
        let sub_dir = cfg.server.subtitle_cache_dir.clone().or_else(|| {
            cfg.server
                .transcode_cache_dir
                .as_ref()
                .or(cfg.server.image_cache_dir.as_ref())
                .and_then(|d| d.parent().map(|p| p.join("subtitles")))
        });
        if let Some(dir) = sub_dir {
            tracing::info!(dir = %dir.display(), "subtitle cache persisting to disk");
            // Spec 030 — OpenSubtitles needs the key and somewhere on the
            // cache volume to keep downloads (never beside the media).
            if let Some(key) = cfg.opensubtitles.key() {
                use pharos_server::opensubtitles::{client::OpenSubtitlesClient, OpenSubtitles};
                let gate = std::sync::Arc::new(pharos_server::opensubtitles::QuotaGate::new());
                match OpenSubtitlesClient::new(
                    key.to_string(),
                    cfg.opensubtitles.login(),
                    gate.clone(),
                ) {
                    Ok(client) => {
                        tracing::info!(
                            dir = %dir.join("opensubtitles").display(),
                            logged_in = cfg.opensubtitles.login().is_some(),
                            "opensubtitles enabled"
                        );
                        let os = OpenSubtitles {
                            provider: std::sync::Arc::new(client),
                            root: dir.join("opensubtitles"),
                            gate,
                        };
                        let job_cfg = pharos_server::opensubtitles::job::JobConfig::from_config(
                            &cfg.opensubtitles,
                        );
                        if job_cfg.languages.is_empty() || job_cfg.max_downloads_per_day == 0 {
                            tracing::info!(
                                "opensubtitles job off (no usable [opensubtitles].languages or max_downloads_per_day = 0)"
                            );
                        } else {
                            pharos_server::opensubtitles::job::spawn(
                                os.clone(),
                                state.stores.clone(),
                                job_cfg,
                                dir.join("opensubtitles-misses.json"),
                                state.is_bg_leader.clone(),
                                state.bg_io.clone(),
                            );
                        }
                        state = state.with_opensubtitles(os);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "opensubtitles disabled: HTTP client failed to build");
                    }
                }
            } else {
                tracing::info!("opensubtitles disabled (no [opensubtitles].api_key)");
            }
            sub_cache = sub_cache.with_disk(dir);
        } else if cfg.opensubtitles.key().is_some() {
            tracing::warn!(
                "opensubtitles disabled: no subtitle cache directory (set [server].subtitle_cache_dir)"
            );
        }
        // Event-window scans (burn gating) share the resident libav pool and
        // yield to live playback via the adaptive bg-I/O gate (a whole-file
        // NFS read ungated starves the very stream that triggered it).
        let sub_cache = sub_cache.with_bg_gate(state.bg_io.clone());
        #[cfg(all(unix, feature = "ffmpeg-lib"))]
        let sub_cache = sub_cache.with_pool(libav_pool.clone());
        state = state.with_subtitle_cache(sub_cache);
    }
    // 005-kindle-conversion — converted-EPUB store. Same "explicit dir, else a
    // sibling of an existing cache dir" rule the subtitle cache uses above; if
    // no cache dir is configured at all this stays `None` and Kindle books
    // download as their original file (the 004-books behaviour).
    let book_dir = cfg.server.book_cache_dir.clone().or_else(|| {
        cfg.server
            .transcode_cache_dir
            .as_ref()
            .or(cfg.server.image_cache_dir.as_ref())
            .and_then(|d| d.parent().map(|p| p.join("books")))
    });
    if let Some(dir) = book_dir {
        tracing::info!(dir = %dir.display(), "converted-book cache enabled");
        state = state.with_book_cache(pharos_server::book_convert::ConvertedBookCache::new(dir));
    }
    if !cfg.server.trickplay_widths.is_empty() {
        if let Some(cache_dir) = cfg.server.trickplay_cache_dir.clone() {
            let trickplay_cache =
                TrickplayCache::new(cache_dir, cfg.server.trickplay_cache_max_bytes);
            #[cfg(all(unix, feature = "ffmpeg-lib"))]
            let trickplay_cache = trickplay_cache.with_pool(libav_pool.clone());
            state = state.with_trickplay_cache(trickplay_cache);
        }
        state = state.with_trickplay_layout(
            cfg.server.trickplay_widths.clone(),
            cfg.server.trickplay_interval_ms,
        );
        // Pre-generate sprite sheets in the background so the request path only
        // ever serves cached tiles (the handler 404s on a miss). Keeps the slow,
        // CPU-heavy whole-video generation off the playback path. The returned
        // handle lets PlaybackInfo bump an actively-watched show to the front.
        if let Some(tp) = state.trickplay.clone() {
            let prio = pharos_server::trickplay_backfill::spawn(
                state.stores.clone(),
                state.is_bg_leader.clone(),
                tp,
                state.subtitles.clone(),
                state.images.clone(),
                state.bg_io.clone(),
                cfg.server.trickplay_widths.clone(),
                cfg.server.trickplay_interval_ms,
            );
            state = state.with_trickplay_priority(prio);
        }
    }
    // FR-906 (ADR-0170) — mark the extras already stored, which the
    // incremental scan skips as unchanged.
    pharos_server::extras_backfill::spawn(
        state.stores.clone(),
        state.is_bg_leader.clone(),
        state.course_roots(),
    );
    // T86 — intro/outro detection sweep on the resident libav pool, gated by
    // the same adaptive bg-IO semaphore so it yields to live playback.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    pharos_server::segment_backfill::spawn(
        state.stores.clone(),
        state.is_bg_leader.clone(),
        state.bg_io.clone(),
        libav_pool.clone(),
    );
    // Whole-file container integrity sweep. Nothing else in pharos ever reads
    // a media file past its header, so damage in the middle of a file is
    // invisible until a viewer hits it — which is how a zeroed region inside
    // an episode was first diagnosed from a Google TV crash report.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    {
        let integrity_memo = integrity_memo_for(&cfg);
        // A window past where the scan found a file's media ends is a filler
        // straight away (B1198): asking the encoder for it only ever fails.
        if let Some(hls) = state.hls.as_ref() {
            let memo = integrity_memo.clone();
            hls.set_source_end_hint(std::sync::Arc::new(move |id| memo.known_end(id)));
        }
        let integrity_sweep =
            std::sync::Arc::new(pharos_server::integrity_sweep::IntegritySweep::default());
        pharos_server::integrity_backfill::spawn(
            state.stores.clone(),
            state.is_bg_leader.clone(),
            state.bg_io.clone(),
            libav_pool.clone(),
            integrity_memo.clone(),
            integrity_sweep.clone(),
        );
        // GET /admin/integrity/damaged reads this — the only way "N files
        // are damaged" turns into which ones without a debug pod on the
        // cache PVC.
        state = state
            .with_integrity_memo(integrity_memo)
            .with_integrity_sweep(integrity_sweep);
    }
    // On-demand full decode checks (admin "Deep check"). Spawns the ffmpeg
    // binary, so it is set up on every backend; it never runs unasked.
    {
        let deep = std::sync::Arc::new(pharos_server::integrity_deep::DeepChecks::new(
            pharos_transcode::worker::exec::ffmpeg_bin(),
            state.bg_io.clone(),
        ));
        state = state.with_integrity_deep(deep);
    }
    // Spec 024 — tempo and energy for every song, for the mix rules. One song
    // at a time behind the background-I/O gate; a song is decoded once.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    pharos_server::audio_analysis::spawn(
        state.stores.clone(),
        state.is_bg_leader.clone(),
        state.bg_io.clone(),
        libav_pool.clone(),
    );
    // Black bars baked into a film's or episode's picture, found once per
    // file so the client can crop to the picture. Same gate as above.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    pharos_server::picture_check::spawn(
        state.stores.clone(),
        state.is_bg_leader.clone(),
        state.bg_io.clone(),
        libav_pool.clone(),
    );
    // Spec 028 — direct and store the effect plan of every anime subtitle
    // track, one item at a time behind the same gate.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    let subtitle_styling = pharos_server::subtitle_styling::spawn(
        state.stores.clone(),
        state.is_bg_leader.clone(),
        state.bg_io.clone(),
        libav_pool.clone(),
        state.subtitles.clone(),
        state.transcode_scheduler.clone(),
        state.lyrics.aligner(),
    );
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    {
        state = state.with_subtitle_styling(subtitle_styling);
    }
    // Spec 040 FR-027 — serve the corrections the policy trusts.
    state = state.with_subtitle_corrections(cfg.subtitle_check.corrections());
    // Spec 040 — check each text subtitle track against its video with the
    // aligner, after karaoke and viewers' transcodes; log and store only
    // until `[subtitle_check].apply`.
    if let Some(queue) = pharos_server::subtitle_check::spawn(
        state.stores.clone(),
        state.is_bg_leader.clone(),
        state.bg_io.clone(),
        state.subtitles.clone(),
        state.transcode_scheduler.clone(),
        state.lyrics.aligner(),
        &cfg.subtitle_check,
    ) {
        state = state.with_subtitle_check(queue);
    }
    // T81 — resolve real cast portraits from TMDB when a key is configured.
    // Gated on the key: with none, this library's people rows keep their
    // legacy (unreachable) thumb paths and the /Persons image route 404s to a
    // placeholder, exactly as before. Provide the key out-of-band via
    // `PHAROS_TMDB_API_KEY` (a k8s Secret env var), never config.toml.
    match cfg.tmdb.api_key.as_deref() {
        Some(key) if !key.is_empty() => {
            state = state.with_person_details_source(std::sync::Arc::new(
                pharos_server::tmdb::TmdbClient::new(key.to_string()),
            ));
            pharos_server::person_image_backfill::spawn(
                state.stores.clone(),
                state.bg_io.clone(),
                pharos_server::tmdb::TmdbClient::new(key.to_string()),
            );
        }
        _ => {
            tracing::info!("T81 person-image backfill disabled (no [tmdb].api_key)");
        }
    }
    // Spec 043 / ADR-0129 — shelve books whose files name no subject, from
    // Open Library. Opt-in: each lookup sends a book's title, author and ISBN.
    if cfg.books.online_subjects {
        let dir = cfg
            .server
            .transcode_cache_dir
            .clone()
            .unwrap_or_else(std::env::temp_dir);
        pharos_server::book_categories::spawn(
            state.stores.clone(),
            state.is_bg_leader.clone(),
            dir.join(".book_subjects.json"),
        );
    } else {
        tracing::info!("book subjects: open library lookups off ([books].online_subjects)");
    }
    // B341 — IMDb and Rotten Tomatoes scores from OMDb, gated on its key.
    match cfg.omdb.api_key.as_deref() {
        Some(key) if !key.is_empty() => {
            pharos_server::ratings::spawn(
                state.stores.clone(),
                pharos_server::omdb::OmdbClient::new(key.to_string()),
                pharos_server::ratings::SweepConfig {
                    daily_limit: cfg.omdb.daily_limit,
                    refresh_ttl_days: cfg.omdb.refresh_ttl_days,
                },
            );
        }
        _ => tracing::info!("B341 ratings sweep disabled (no [omdb].api_key)"),
    }
    // T9 — online metadata/artwork enrichment (TMDB movies, TVDB→TMDB
    // episodes). Gated on a provider key AND the extracted-image cache being
    // configured (art download has nowhere to land otherwise); mirrors the
    // T81 spawn above. Provide keys out-of-band via `PHAROS_TMDB_API_KEY` /
    // `PHAROS_TVDB_API_KEY`, never config.toml.
    {
        let tmdb = match cfg.tmdb.api_key.as_deref() {
            Some(key) if !key.is_empty() => Some(pharos_server::tmdb::TmdbEnricher(
                pharos_server::tmdb::TmdbClient::new(key.to_string()),
            )),
            _ => None,
        };
        let tvdb = match cfg.tvdb.api_key.as_deref() {
            Some(key) if !key.is_empty() => Some(pharos_server::tvdb::TvdbEnricher(
                pharos_server::tvdb::TvdbClient::new(key.to_string()),
            )),
            _ => None,
        };
        // MusicBrainz is gated on a contact address rather than a key: their
        // policy requires an identifying User-Agent and blocks clients without
        // one, so the feature stays off until an operator states theirs.
        let musicbrainz = cfg
            .musicbrainz
            .contact()
            .map(pharos_server::musicbrainz::MusicBrainzClient::new);
        if musicbrainz.is_none() {
            tracing::info!(
                "musicbrainz album-art disabled (no [musicbrainz].contact / PHAROS_MUSICBRAINZ_CONTACT)"
            );
        }
        let any_provider = tmdb.is_some() || tvdb.is_some() || musicbrainz.is_some();
        match (any_provider, state.images.clone()) {
            (true, Some(images)) => {
                pharos_server::metadata_backfill::spawn(
                    state.stores.clone(),
                    state.bg_io.clone(),
                    std::sync::Arc::new(images),
                    tmdb,
                    tvdb,
                    musicbrainz,
                    cfg.metadata.clone(),
                    state.is_bg_leader.clone(),
                    state.artwork_epoch.clone(),
                );
            }
            (true, None) => {
                tracing::warn!(
                    "T9 metadata backfill disabled: provider key set but no image cache configured"
                );
            }
            (false, _) => {
                tracing::info!(
                    "T9 metadata backfill disabled (no [tmdb]/[tvdb] api_key, no [musicbrainz].contact)"
                );
            }
        }
    }
    // B1180 — repair artwork rows whose file is gone. Needs no provider key or
    // image cache, so it is not gated like the enrichment loop above. It runs
    // only on the background leader.
    pharos_server::stale_artwork::spawn(
        state.stores.clone(),
        state.bg_io.clone(),
        state.is_bg_leader.clone(),
        cfg.metadata.repair_stale_artwork,
        state.artwork_epoch.clone(),
    );
    // Cap the extracted-image cache. Unlike the trickplay/HLS caches it has no
    // in-line eviction, so on a large library posters/backdrops/thumbs/scaled
    // artwork can slowly fill the shared cache volume. A periodic janitor
    // recounts the tree and evicts the oldest files once it exceeds the cap
    // (evicted images are re-extracted on next request). Disabled when the cap
    // is 0 (unbounded — the historical behaviour).
    if cfg.server.image_cache_max_bytes > 0 {
        if let Some(images) = state.images.clone() {
            let cap = cfg.server.image_cache_max_bytes;
            // Phase B2 — only the bg-leader replica evicts, so two replicas
            // don't fight over (and re-extract) the same shared cache tree.
            let is_leader = state.is_bg_leader.clone();
            tokio::spawn(async move {
                // Warm up, then sweep every 10 minutes.
                tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(600));
                loop {
                    tick.tick().await;
                    if !is_leader.load(std::sync::atomic::Ordering::Relaxed) {
                        continue;
                    }
                    images.enforce_cap(cap).await;
                }
            });
            tracing::info!(
                cap_bytes = cfg.server.image_cache_max_bytes,
                "image cache janitor enabled"
            );
        }
    }
    // Cap the on-disk HLS segment tree. The in-memory LRU starts empty at boot
    // and never tracks `_contaudio/` or `_audiohls/` sessions, so a periodic
    // leader-only sweep recounts the generation root and evicts the oldest
    // pre-restart segments and finished audio sessions once disk usage exceeds
    // the cap.
    if cfg.server.transcode_cache_max_bytes > 0 {
        if let Some(hls) = state.hls.clone() {
            let is_leader = state.is_bg_leader.clone();
            tokio::spawn(async move {
                // Warm up, then sweep every 5 minutes.
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
                loop {
                    tick.tick().await;
                    if !is_leader.load(std::sync::atomic::Ordering::Relaxed) {
                        continue;
                    }
                    hls.enforce_cap().await;
                }
            });
            tracing::info!(
                cap_bytes = cfg.server.transcode_cache_max_bytes,
                "hls cache janitor enabled"
            );
        }
    }
    if let Some(backend) = build_live_tv_backend(
        cfg.server.live_tv_m3u.clone(),
        cfg.server.live_tv_xmltv.clone(),
    )
    .await
    .map_err(|e| AppError::Io(std::io::Error::other(e.to_string())))?
    {
        state = state.with_live_tv(backend);
    }
    state = state.with_log_dir(cfg.obs.log_dir.clone());
    let report_store = cfg.obs.resolved_report_dir().map(|dir| {
        pharos_server::client_reports::ReportStore::new(dir, cfg.obs.report_retention_days)
    });
    match &report_store {
        Some(store) => {
            tracing::info!(
                dir = %store.dir().display(),
                retention_days = cfg.obs.report_retention_days,
                "client problem reports enabled"
            );
            let store = store.clone();
            let is_leader = state.is_bg_leader.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(REPORT_EXPIRY_PERIOD);
                loop {
                    tick.tick().await;
                    if !is_leader.load(std::sync::atomic::Ordering::Relaxed) {
                        continue;
                    }
                    if let Err(e) = store.expire(std::time::SystemTime::now()).await {
                        tracing::warn!(
                            dir = %store.dir().display(),
                            error = %e,
                            "client report expiry sweep failed"
                        );
                    }
                }
            });
        }
        None => tracing::info!(
            "client problem reports disabled: neither [obs].report_dir nor [obs].log_dir is set"
        ),
    }
    state = state.with_client_reports(report_store);
    // Dashboard storage panel (`GET /System/Info/Storage`) — report disk
    // usage for the real configured cache/transcode/subtitle/log/web dirs.
    // `program_data` is left unset (the handler falls back to the advertised
    // data path); every unset slot statvfs's its advertised default's nearest
    // existing ancestor, so the panel always shows real figures.
    state = state.with_storage_folders(pharos_server::state::StorageFolders {
        cache: cfg.server.image_cache_dir.clone(),
        image_cache: cfg.server.image_cache_dir.clone(),
        program_data: None,
        log: cfg.obs.log_dir.clone(),
        metadata: cfg.server.subtitle_cache_dir.clone(),
        transcodes: cfg.server.transcode_cache_dir.clone(),
        web: cfg.server.ui_dir.clone(),
    });
    state = state.with_played_threshold_pct(cfg.server.played_threshold_pct);
    state = state.with_min_resume(cfg.server.min_resume_pct, cfg.server.min_resume_secs);
    state = state.with_dlna_enabled(cfg.server.dlna_enabled);
    state = state.with_progress_persist_interval(std::time::Duration::from_secs(
        cfg.server.playback_progress_persist_secs,
    ));
    state = state.with_user_defaults(cfg.user_defaults.clone());
    state = state.with_remote_default_bitrate_bps(cfg.server.remote_default_bitrate_bps);
    state = state.with_enforce_video_range(cfg.server.enforce_video_range);
    state = state.with_scan_rate_limit_ms(cfg.server.scan_rate_limit_ms);
    state = state.with_series_identity_repair(cfg.metadata.series_identity_repair);
    state = state.with_scan_probe_concurrency(cfg.server.scan_probe_concurrency);
    let trusted_proxies =
        pharos_server::client_ip::TrustedProxies::parse(&cfg.server.trusted_proxies)
            .map_err(pharos_server::config::ConfigError::TrustedProxies)?;
    let per_address_limits = !trusted_proxies.is_empty();
    state = state.with_login_throttle(cfg.server.login_throttle, trusted_proxies);
    state.login_throttle.record_state();
    state.guest_passes.set_enabled(cfg.together.guest_passes);
    // 009 — the TV sessions `/Sessions` lists. Absent unless `[[cast.tvs]]` is
    // configured, which leaves `/Sessions` exactly as it was.
    let cast_directory = (!cfg.cast.tvs.is_empty()).then(|| {
        pharos_server::cast_directory::RuntimeCastDirectory::new(
            cfg.cast.clone(),
            state.cast.clone(),
            state.stores.clone(),
        )
    });
    if let Some(directory) = &cast_directory {
        state.cast_directory = Some(directory.clone());
    }
    let app_state = web::Data::new(state);
    // Off the startup path: one argon2 verify per account (B271).
    let empty_check_state = app_state.clone();
    tokio::spawn(async move {
        if let Err(e) =
            pharos_server::services::auth::report_empty_password_accounts(empty_check_state).await
        {
            tracing::error!(error = %e, "could not check accounts for an empty password");
        }
    });

    // Phase B2 — elect the background-work singleton. Under Postgres this
    // holds an advisory lock so exactly one replica runs the DB-writing
    // background loops during a rolling-deploy surge; the loops below gate on
    // `is_bg_leader`. Under SQLite this wins immediately.
    pharos_server::state::AppState::spawn_bg_leadership(app_state.clone().into_inner());
    // B1490: keeps the leases of the play sessions this replica's grants hold.
    std::sync::Arc::clone(&app_state.play_holds).spawn_renewal();

    // LIB-A9 — tiered library change-detection. Each media root picks the best
    // mode it can sustain (native watch on a local fs when the `watch` feature
    // is built + enabled; periodic incremental rescan on network/fuse roots or
    // when watch is off; manual /Library/Refresh as the floor). Deltas
    // broadcast to /socket via the same A4 mechanism the manual refresh uses.
    // The guards keep native watches alive for the process lifetime.
    let _library_watch_guards = {
        use pharos_server::library_watch::{spawn_for_roots, WatchConfig};
        let watch_cfg = WatchConfig {
            watch_enabled: cfg.server.library_watch_enabled,
            poll_interval: std::time::Duration::from_secs(cfg.server.library_poll_interval_secs),
            rate_limit_ms: cfg.server.scan_rate_limit_ms,
        };
        let rate_limit_ms = cfg.server.scan_rate_limit_ms;
        let series_identity_repair = cfg.metadata.series_identity_repair;
        let probe_concurrency = cfg.server.scan_probe_concurrency;
        // Adaptive backpressure — the periodic incremental rescan draws its
        // probe reads through the same shared I/O gate the server shrinks
        // during live playback, so it paces itself down while streaming.
        let io_gate = app_state.bg_io.clone();
        // 004-books — a book's cover lives inside the file, so the scan writes
        // it into the image cache and records THAT path as Primary artwork.
        // `None` when no image cache is configured: books then index without
        // covers, exactly as every other item does under the same config.
        let cover_sink: Option<std::sync::Arc<dyn pharos_scanner::fs::CoverSink>> =
            app_state.images.clone().map(|cache| {
                std::sync::Arc::new(pharos_server::book_cover::ImageCacheCoverSink::new(cache))
                    as std::sync::Arc<dyn pharos_scanner::fs::CoverSink>
            });
        // P48 — same prober selection as the CLI scan + admin refresh paths.
        // The closure builds a fresh owned scanner per root (each spawned task
        // owns its own — the prober isn't required to be Clone).
        let scan_memo = probe_memo_for(&cfg);
        let course_state = app_state.clone();
        let make_scanner = move || {
            let course_roots = course_state.course_roots();
            #[cfg(all(unix, feature = "ffmpeg-lib"))]
            let s =
                pharos_scanner::FsScanner::new(pharos_scanner::LibavProber::with_discovered_bin())
                    .with_rate_limit_ms(rate_limit_ms)
                    .with_probe_concurrency_opt(probe_concurrency)
                    .with_probe_memo(scan_memo.clone())
                    .with_series_identity_repair(series_identity_repair)
                    .with_course_roots(course_roots)
                    .with_io_gate(io_gate.clone());
            #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
            let s = pharos_scanner::FsScanner::new(pharos_scanner::FfmpegProber::new())
                .with_rate_limit_ms(rate_limit_ms)
                .with_probe_concurrency_opt(probe_concurrency)
                .with_probe_memo(scan_memo.clone())
                .with_series_identity_repair(series_identity_repair)
                .with_course_roots(course_roots)
                .with_io_gate(io_gate.clone());
            match cover_sink.clone() {
                Some(sink) => s.with_cover_sink(sink),
                None => s,
            }
        };
        spawn_for_roots(app_state.clone(), &scan_roots, watch_cfg, make_scanner)
    };

    // Backfill the existing library's text subtitles into the persistent cache
    // (playback-gated) so a viewer's first play of any already-indexed title
    // finds warm subs, not a cold ~30 s whole-file demux. New/changed items are
    // warmed at scan time; this covers everything already on disk.
    // Adaptive background-I/O regulator: throttles scan probes + subtitle
    // warm-demuxes down to a trickle while a client is streaming so they never
    // starve live playback, then reopens when quiet.
    pharos_server::state::AppState::spawn_bg_io_regulator(app_state.clone().into_inner());
    // B34 — NO separate library-wide subtitle warm-all: the trickplay
    // backfill sweep already warms each item's subtitles + fonts right after
    // its sprites (newest-first). Running both walkers concurrently starved
    // trickplay COMPLETELY: the warm-all's cold whole-file demuxes (minutes
    // each) monopolized the shared bg_io gate AND all 4 libav pool workers
    // (pool `permits.acquire()` has no timeout), so even the gate-bypassing
    // priority path queued forever — live coverage after days: 119/12100.
    // Single-item playback-priority warms (PlaybackInfo) are untouched.
    // Phase B1 — evict stale durable transcode-session rows (failover
    // breadcrumbs) so the table doesn't grow unbounded.
    app_state.transcode_sessions.spawn_pruner();

    // Per-replica member-sink table: the group actors deliver into it and the
    // `/socket` layer registers each socket's sink. On a single replica this is
    // direct in-process delivery (`LocalDelivery`); the multi-replica Postgres
    // path swaps in a bus-backed delivery + per-group ownership (Phase B4.3d).
    let member_sinks = pharos_sync::MemberSinks::new();
    let local_registry = || {
        GroupRegistry::spawn(std::sync::Arc::new(pharos_sync::LocalDelivery::new(
            member_sinks.clone(),
        )))
    };
    #[cfg(feature = "postgres")]
    let group_registry = {
        let is_postgres = cfg.database.url.starts_with("postgres://")
            || cfg.database.url.starts_with("postgresql://");
        if is_postgres {
            match pharos_server::sync_distributed::build(
                app_state.stores.clone(),
                &cfg.database.url,
                member_sinks.clone(),
            )
            .await
            {
                Ok(reg) => {
                    tracing::info!("SyncPlay: distributed multi-replica coordinator active");
                    reg
                }
                Err(e) => {
                    tracing::error!(error = %e, "SyncPlay distributed init failed; single-replica fallback");
                    local_registry()
                }
            }
        } else {
            local_registry()
        }
    };
    #[cfg(not(feature = "postgres"))]
    let group_registry = local_registry();
    let group_registry = web::Data::new(group_registry);
    // The Together page's live list (017 groups topic).
    app_state
        .events
        .follow_groups(group_registry.subscribe_listing());
    // T83 — GC orphaned SyncPlay snapshots (a crash/kill skips the actor's
    // own remove-on-empty; without this the sync_groups table grew forever
    // and B24 recovery could re-attach a device to week-old leftovers).
    pharos_server::sync_recovery::spawn_snapshot_janitor(app_state.stores.clone());

    // Held progress reports are written by this tick when their client goes
    // quiet, and once more on the way out so a rolling deploy loses none.
    let progress_writes = app_state.progress_writes.clone();
    let progress_store = app_state.stores.clone();
    // The tick is stopped by this token, never aborted: an abort could land
    // between taking a report out of the hold and writing it.
    let progress_flusher_stop = tokio_util::sync::CancellationToken::new();
    let progress_flusher = progress_writes.flush_period().map(|period| {
        let (writes, store) = (progress_writes.clone(), progress_store.clone());
        let stop = progress_flusher_stop.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(period);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tick.tick() => {}
                }
                // Once started, a flush runs to the end before `stop` is
                // looked at again.
                pharos_server::progress_writes::flush_due(
                    &writes,
                    &store,
                    std::time::Instant::now(),
                )
                .await;
            }
        })
    });
    // B29 — hydrate fresh persisted groups at boot so the ghost prune can
    // dissolve no-show parties within minutes instead of them haunting the
    // join picker until the janitor's 48h cutoff.
    pharos_server::sync_recovery::spawn_boot_reconciliation(
        app_state.stores.clone(),
        group_registry.get_ref().clone(),
    );
    // Bridges the HTTP `/SyncPlay/*` command surface (keyed by deviceId) to the
    // per-`/socket` group member sinks. One instance shared across workers.
    let session_hub = web::Data::new(pharos_sync::SessionHub::new());
    let token_resolver: TokenResolverData = sync_resolver::build(app_state.clone().into_inner());
    // 009 — cast seats. Inert (no task) unless `[[cast.tvs]]` is configured.
    pharos_server::cast_service::start_service(
        &app_state.cast,
        pharos_server::cast_service::CastDeps {
            hub: session_hub.get_ref().clone(),
            registry: group_registry.get_ref().clone(),
            sinks: member_sinks.clone(),
            stores: app_state.stores.clone(),
        },
        &cfg.cast,
    );
    if let Some(directory) = &cast_directory {
        directory.bind_registry(group_registry.get_ref().clone());
        directory.spawn_refresher(app_state.bus.clone());
    }
    app_state.sync.install(pharos_server::group_ops::SyncDeps {
        hub: session_hub.get_ref().clone(),
        registry: group_registry.get_ref().clone(),
        sinks: member_sinks.clone(),
        socket_loss_grace: pharos_server::group_ops::SOCKET_LOSS_GRACE,
    });
    // ADR-0173 — guest passes end with their group, their window or evening.
    pharos_server::services::guest_pass::spawn_sweeper(app_state.clone());
    let member_sinks_data = web::Data::new(member_sinks);
    let token_resolver_data = web::Data::new(token_resolver);

    // Probes whose readiness must flip true before /readyz returns 200.
    let readiness = ReadinessHandle::spawn(&["process", "store"]);
    readiness.mark("process").await?;
    readiness.mark("store").await?;
    // B1531 — /readyz also fails once the media share cannot be read, so the
    // chart's selfHeal reaper replaces the pod with a fresh mount.
    let media_share = pharos_server::media_share::MediaShare::global();
    media_share.set_roots(cfg.media.scan_roots());
    // ADR-0156, ADR-0158 — when the chart names this pod's Deployment, a
    // share that breaks asks for a rollout restart, and /readyz stays up
    // until the pod is replaced so browsing keeps working.
    let self_restart = pharos_server::self_restart::SelfRestart::global();
    match pharos_server::self_restart::KubeRestarter::from_env() {
        Some(Ok(restarter)) => {
            tracing::info!(
                target_deployment = %pharos_server::self_restart::Restarter::target(&restarter),
                "self-restart: on; a broken media share asks for a rollout restart"
            );
            self_restart.set_restarter(std::sync::Arc::new(restarter));
            media_share.on_broken(move |why| self_restart.on_share_broken(why));
        }
        Some(Err(error)) => tracing::error!(
            error = %error,
            "self-restart: configured but unusable; a broken media share fails /readyz instead"
        ),
        None => tracing::info!("self-restart: off (PHAROS_SELF_RESTART_DEPLOYMENT unset)"),
    }

    // T48 phase 2 — opt-in SSDP responder so LAN DLNA / UPnP control
    // points discover us. The task owns its own UDP socket; we keep a
    // handle so the runtime tears it down on shutdown.
    if cfg.server.ssdp_enabled && !cfg.server.dlna_enabled {
        tracing::warn!(
            "ssdp_enabled is set but dlna_enabled is not: not advertising DLNA routes that answer 404"
        );
    }
    let _ssdp_guard = if cfg.server.ssdp_enabled && cfg.server.dlna_enabled {
        let advertise = cfg.server.ssdp_advertise_url.clone().unwrap_or_else(|| {
            format!("http://{}", cfg.server.bind.replace("0.0.0.0", "127.0.0.1"))
        });
        match pharos_discovery::ssdp::SsdpResponder::spawn(
            app_state.server_id.clone(),
            app_state.server_name.clone(),
            advertise,
        )
        .await
        {
            Ok(g) => Some(g),
            Err(e) => {
                tracing::warn!(error = %e, "ssdp responder failed to bind; LAN discovery disabled");
                None
            }
        }
    } else {
        None
    };

    // B26 — observe SIGTERM/SIGINT BEFORE actix runs its own graceful
    // shutdown, so socket-teardown paths can tell a draining process from a
    // departing client and leave SyncPlay memberships (+ persisted group
    // snapshots) intact for the next replica to recover.
    #[cfg(unix)]
    let play_holds = app_state.play_holds.clone();
    // Joined before `serve` returns, so the drain's lease releases are not
    // dropped with the runtime.
    #[cfg(unix)]
    let lease_drain = tokio::spawn(async move {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "SIGTERM listener failed to install");
                return;
            }
        };
        let mut int = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "SIGINT listener failed to install");
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        tracing::info!("shutdown signal observed — draining (SyncPlay memberships preserved)");
        pharos_server::state::begin_shutdown();
        // B1490: the replica taking over may now take this one's streams over.
        play_holds.drain().await;
    });

    let handle_for_app = readiness.clone();
    let ui_bundle = match cfg.server.ui_dir.as_deref() {
        Some(dir) => {
            let bundle = std::sync::Arc::new(pharos_server::ui::UiBundle::load(dir)?);
            tracing::info!(ui_dir = %dir.display(), files = bundle.file_count(), "pharos-ui served at /ui/");
            Some(bundle)
        }
        None => None,
    };
    // ADR 0172: the asset links document, rendered once; none → the path 404s.
    let app_links = cfg.server.app_links.render();
    pharos_server::app_links::log_boot(&cfg.server.app_links, app_links.is_some());
    // Spec 017: off unless [server.native_api].enabled. The connection caps
    // are shared by every worker, so they are built once here.
    pharos_server::api::pharos::rpc::record_state(&cfg.server.native_api);
    let native_api = cfg.server.native_api.clone();
    let native_limits = pharos_server::api::pharos::rpc::limits::ConnectionLimits::default()
        .with_per_ip(per_address_limits);
    let server = HttpServer::new(move || {
        // Permissive CORS so browser-hosted Jellyfin clients (jellyfin-web,
        // Dioxus UI served from a separate origin) can reach the API.
        // Production should narrow this — tracked under §B if it bites.
        let cors = Cors::default()
            .allow_any_origin()
            .allow_any_method()
            .allow_any_header()
            .expose_any_header()
            .max_age(3600);
        App::new()
            .app_data(web::Data::new(handle_for_app.clone()))
            .app_data(web::Data::new(pharos_server::health::MediaReadiness {
                share: media_share,
                restart: Some(self_restart),
            }))
            .app_data(app_state.clone())
            .app_data(group_registry.clone())
            .app_data(session_hub.clone())
            .app_data(member_sinks_data.clone())
            .app_data(token_resolver_data.clone())
            // actix runs `.wrap()` layers in REVERSE registration order
            // (last registered = outermost = first on ingress). We want
            // ingress order: cors -> LowercasePath -> RedMetrics ->
            // TracingLogger -> router, so that the path is lowercased
            // BEFORE RedMetrics/TracingLogger label it — otherwise
            // jellyfin-web's PascalCase paths miss the (lowercase-only)
            // route patterns and RedMetrics falls back to the concrete
            // URI, exploding Prometheus label cardinality (one series per
            // item id). To get that ingress order, register bottom-up.
            .wrap(actix_web::middleware::from_fn(
                pharos_server::middleware::sign_image_tags,
            ))
            .wrap(pharos_server::middleware::nosniff())
            .wrap(actix_web::middleware::from_fn(
                pharos_server::middleware::timing_allow_origin,
            ))
            .wrap(pharos_server::middleware::CookieBackfill)
            .wrap(TracingLogger::<pharos_server::obs::StatusRootSpanBuilder>::new())
            .wrap(RedMetrics)
            .wrap(LowercasePath)
            .wrap(cors)
            .configure(pharos_server::app_links::configure(app_links.clone()))
            .configure(router::configure_app(
                ui_bundle.clone(),
                native_api.clone(),
                native_limits.clone(),
            ))
    })
    .workers(pharos_server::http_workers::choose(cfg.server.http_workers))
    .bind(&cfg.server.bind)?
    // Phase B3 — we own the SIGTERM/SIGINT → graceful-drain sequencing
    // below, so actix must not install its own signal handlers (which would
    // stop the server immediately, before the LB drains).
    .disable_signals()
    // In-flight requests (including a live segment GET) get this long to
    // finish after the graceful stop begins before being force-dropped.
    .shutdown_timeout(30)
    .run();

    // Phase B3 — graceful drain. On SIGTERM (rolling deploy) or SIGINT:
    // flip /readyz unready, wait `drain_grace_secs` for the load balancer to
    // observe it and stop routing new requests, then stop the server
    // gracefully (in-flight requests get `shutdown_timeout`). This keeps a
    // deploy from cutting a viewer mid-segment.
    let drain_handle = server.handle();
    let drain_readiness = readiness.clone();
    let drain_grace = cfg.server.drain_grace_secs;
    tokio::spawn(async move {
        await_shutdown_signal().await;
        tracing::info!(
            grace_secs = drain_grace,
            "shutdown signal received; draining"
        );
        let _ = drain_readiness.drain().await;
        tokio::time::sleep(std::time::Duration::from_secs(drain_grace)).await;
        // #1 — the pod has now been unready for `drain_grace`, long enough for
        // the LB / k8s Service to drop it from the endpoints. Close the live
        // SyncPlay /sockets so their clients reconnect immediately to the
        // already-Ready new pod (which is the only endpoint left), instead of
        // riding jellyfin-web's post-deploy exponential backoff. Membership is
        // preserved (B26) for the new pod to recover; commands issued in the
        // reconnect gap are recovered from the persisted membership.
        pharos_server::state::drain_sockets();
        drain_handle.stop(true).await;
    });

    let served = server.await;
    // The server has stopped, so no report can arrive after this flush, which
    // runs whether it stopped cleanly or not.
    progress_flusher_stop.cancel();
    if let Some(flusher) = progress_flusher {
        // Wait for a flush in progress, so nothing it took is missing from
        // the hold when the final flush looks. A write is limited to 5 s, so
        // this cannot hang.
        if let Err(e) = flusher.await {
            tracing::error!(error = %e, "progress flush tick ended abnormally");
        }
    }
    let outcome = pharos_server::progress_writes::flush_all_within(
        &progress_writes,
        &progress_store,
        pharos_server::progress_writes::SHUTDOWN_FLUSH_DEADLINE,
    )
    .await;
    if outcome.abandoned > 0 {
        tracing::warn!(
            written = outcome.written,
            abandoned = outcome.abandoned,
            "held playback progress abandoned on shutdown"
        );
    } else {
        tracing::info!(
            written = outcome.written,
            "held playback progress written on shutdown"
        );
    }
    // B1490: let the drain's lease releases finish, so the replica taking
    // over can keep this one's streams at once. Bounded: if the store is
    // unreachable the leases lapse on their own after 30 s.
    #[cfg(unix)]
    if pharos_server::state::is_shutting_down() {
        match tokio::time::timeout(LEASE_DRAIN_DEADLINE, lease_drain).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "play session lease drain ended abnormally"),
            Err(_) => tracing::warn!(
                deadline_secs = LEASE_DRAIN_DEADLINE.as_secs(),
                "play session leases not all let go before shutdown; they lapse on their own"
            ),
        }
    }
    served?;
    // P31 — shutdown reached. If the SSDP responder is alive, send
    // byebye frames so DLNA clients drop pharos immediately instead
    // of waiting out the CACHE-CONTROL TTL.
    if let Some(g) = _ssdp_guard.as_ref() {
        g.send_byebye().await;
    }
    Ok(())
}

// Both `test` AND `debug_assertions`: the seed helpers it exercises are
// `#[cfg(debug_assertions)]`, so a release test build (e.g. `nix flake check`'s
// clippy) that has `cfg(test)` but not `debug_assertions` would reference items
// compiled out.
#[cfg(all(test, debug_assertions))]
mod seed_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use pharos_core::{MediaKind, MediaStore};

    // register_seed_items must persist the 3-episode series (ids 5-7) with
    // SeriesInfo adjacency and the multitrack item (id 8), on top of the
    // legacy 1-4. Pure DB path — no ffmpeg, paths are synthetic.
    #[tokio::test]
    async fn register_seed_items_persists_series_and_multitrack() {
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let p = |s: &str| std::path::PathBuf::from(format!("/seed/{s}"));
        let paths = SeedPaths {
            movie: p("fixture-1.webm"),
            movie2: p("fixture-2.webm"),
            episode_legacy: p("fixture-3.webm"),
            audio: p("fixture-4.webm"),
            series_eps: [
                p("TV/Playwright Show/Season 01/Playwright Show - S01E01.webm"),
                p("TV/Playwright Show/Season 01/Playwright Show - S01E02.webm"),
                p("TV/Playwright Show/Season 01/Playwright Show - S01E03.webm"),
            ],
            other_show_ep: p("TV/Another Show/Season 01/Another Show - S01E01.webm"),
            epub: p("Playwright Book.epub"),
            cbz: p("Playwright Comic.cbz"),
            pdf: p("Playwright Manual.pdf"),
            multitrack: p("multitrack.mkv"),
        };
        register_seed_items(&stores, &paths).await.unwrap();

        // Legacy item still present.
        assert_eq!(stores.get(1).await.unwrap().kind, MediaKind::Movie);
        // The three series episodes carry ordered SeriesInfo.
        for (id, ep) in [(5u64, 1u32), (6, 2), (7, 3)] {
            let item = stores.get(id).await.unwrap();
            assert_eq!(item.kind, MediaKind::Episode);
            let s = item.series.expect("SeriesInfo set");
            assert_eq!(s.series_name, "Playwright Show");
            assert_eq!(s.season_number, Some(1));
            assert_eq!(s.episode_number, Some(ep));
            assert_eq!(s.series_folder.as_deref(), Some("/seed/TV/Playwright Show"));
        }
        // A second show, so a TV library lists two series.
        let other = stores
            .get(12)
            .await
            .unwrap()
            .series
            .expect("SeriesInfo set");
        assert_eq!(other.series_name, "Another Show");
        // The multitrack clip is registered as a Movie.
        assert_eq!(stores.get(8).await.unwrap().kind, MediaKind::Movie);

        // 004-books — both reader fixtures. The PATHS are what decide which
        // reader jellyfin-web offers (`canPlayItem` tests the extension and
        // nothing else), so a seed that registered the right kind against the
        // wrong path would open no reader at all and say nothing about it.
        for (id, ext, fmt, pages) in [
            (9u64, "epub", pharos_core::BookFormat::Epub, None),
            (10, "cbz", pharos_core::BookFormat::Comic, Some(2)),
            (11, "pdf", pharos_core::BookFormat::Pdf, Some(1)),
        ] {
            let item = stores.get(id).await.unwrap();
            assert_eq!(item.kind, MediaKind::Book, "id {id}");
            assert!(
                item.path.to_string_lossy().ends_with(ext),
                "id {id} must end in .{ext} or every reader declines silently, got {}",
                item.path.display()
            );
            let bm = item.book.expect("a Book row must carry BookMeta");
            assert_eq!(bm.format, fmt, "id {id}");
            assert_eq!(bm.page_count, pages, "id {id}");
        }
    }
}

#[cfg(all(test, debug_assertions))]
mod seed_pdf_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// The seeded PDF is hand-assembled, xref offsets and all, so it is worth
    /// proving it actually parses rather than discovering in a browser that a
    /// ten-byte drift made it unopenable. Parsed by the same reader the scanner
    /// uses, which is also what will read it during a real scan.
    #[tokio::test]
    async fn the_seeded_pdf_is_a_valid_single_page_pdf() {
        let td = tempfile::tempdir().unwrap();
        let p = td.path().join("Playwright Manual.pdf");
        write_seed_pdf(&p).await.unwrap();

        let meta = pharos_scanner::book::pdf::read_pdf(&p)
            .expect("a hand-built PDF with a wrong xref offset fails exactly here");
        assert_eq!(meta.page_count, Some(1));
        assert_eq!(meta.title.as_deref(), Some("Playwright Manual"));
        assert_eq!(meta.author.as_deref(), Some("Alan Turing"));

        // pdf.js reads the same header; a file not starting with %PDF- is
        // rejected before anything else happens.
        let bytes = std::fs::read(&p).unwrap();
        assert!(bytes.starts_with(b"%PDF-"), "must carry a PDF header");
        assert!(bytes.ends_with(b"%%EOF\n"), "must carry a trailer");
    }
}

#[cfg(test)]
mod require_password_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::require_password;

    #[test]
    fn empty_password_is_refused_before_any_store_work() {
        let err = require_password("").unwrap_err();
        assert_eq!(
            err.to_string(),
            "a password is required: pass --password or set PHAROS_ADMIN_PASSWORD"
        );
    }

    #[test]
    fn non_empty_password_is_accepted() {
        assert!(require_password("x").is_ok());
    }
}
