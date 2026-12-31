//! The native web UI (009): screens over `pharos-client`'s `PharosApi`,
//! served at `/`. The older REST panes stay reachable at `/manage`.

pub mod account;
pub mod account_settings;
pub mod activity;
// 025: socket, token file and QuickConnect loop for the Android TV app.
#[cfg(target_os = "android")]
pub mod android;
pub mod annotate;
pub mod app;
pub mod appearance;
pub mod approve_device;
pub mod art;
pub mod audiobook;
pub mod backdrop;
pub mod bars;
pub mod browse;
pub mod check_match;
pub mod damage;
pub mod depth;
pub mod diagnostics;
pub mod favourites;
pub mod find;
pub mod gapless;
pub mod grid_window;
pub mod group_app;
pub mod guest_invite;
pub mod guest_page;
// 014: the network Together client, shared by the browser and the TV app.
pub mod download_driver;
pub mod download_queue;
#[cfg(any(
    all(feature = "web", target_arch = "wasm32"),
    all(feature = "mobile", target_os = "android")
))]
mod group_rpc;
pub mod group_session;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
pub mod hls_page;
pub mod hls_trace;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod hls_web;
pub mod kept;
pub mod kept_video;
#[cfg(not(target_arch = "wasm32"))]
pub mod kept_video_disk;
pub mod kept_video_view;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod kept_video_web;
pub mod kept_view;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod kept_web;
pub mod keymap;
pub mod keys;
pub mod letters;
pub mod link_in;
pub mod listen;
pub mod live;
pub mod load_once;
pub mod lyrics;
pub mod machine;
pub mod manage;
pub mod mixes;
pub mod music_bridge;
pub mod my_devices;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod offline_art_web;
pub mod offline_device;
pub mod offline_library;
pub mod offline_names;
pub mod offline_progress;
pub mod offline_start;
pub mod offline_ui;
pub mod offline_video;
pub mod offline_view;
pub mod paging;
pub mod palette;
pub mod person;
#[cfg(not(any(
    all(feature = "web", target_arch = "wasm32"),
    all(feature = "mobile", target_os = "android")
)))]
#[path = "host.rs"]
mod platform;
// 025: the Android TV app's WebView, reached through `document::eval`.
#[cfg(all(feature = "mobile", target_os = "android"))]
#[path = "android_page.rs"]
mod platform;
/// Opens and registers the phone's store of downloaded video (ADR 0145).
#[cfg(all(feature = "mobile", target_os = "android"))]
pub use platform::register_video_store as register_phone_video_store;
#[cfg(all(feature = "mobile", target_os = "android"))]
pub use platform::use_server_proxy;
pub mod page_focus;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
#[path = "web.rs"]
mod platform;
pub mod playback;
pub mod playback_settings;
pub mod playlists;
pub mod ports;
/// For the non-native player's `<video>` (V455).
pub use platform::lift_cues_as_shown;

/// Moves keyboard focus to the element `id` once the render that adds it has
/// landed: for a confirm or form a button opens, and back to that button when
/// it closes.
pub fn focus_after_render(id: String) {
    dioxus::prelude::spawn(async move {
        platform::sleep_ms(0).await;
        platform::focus_by_id(&id);
    });
}
/// A console/log line from the Manage screen's actions.
pub fn log_info(message: &str) {
    platform::info(message);
}
/// A warning console/log line from the Manage screen's actions.
pub fn log_warn(message: &str) {
    platform::warn(message);
}
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod comic_web;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod pdf_web;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod sw_web;
/// Registers the browser's store of downloaded video (ADR 0143) and restarts
/// downloads a closed page left half done; the browser build calls it once.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
pub use kept_video_web::register as register_video_store;
/// Registers the shell's service worker (ADR-0110); the browser build calls
/// it once at start.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
pub use sw_web::register as register_service_worker;
pub mod preplay;
pub mod privacy;
pub mod quality;
pub mod queue;
pub mod rails;
pub mod reader;
pub mod reader_passwords;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod reader_web;
pub mod report;
pub mod resume;
pub mod revisit;
pub mod root_data;
pub mod route;
pub mod scrub;
pub mod seek_wait;
pub mod seen;
pub mod settings;
pub mod shell;
pub mod show_tracks;
pub mod song_gap;
pub mod source;
pub mod stage;
pub mod stereo;
pub mod style_picker;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod subs_web;
pub mod subtitle_look;
pub mod subtitles;
pub mod tile_menu;
pub mod together;
pub mod together_view;
// The device token and its user in one file (android.rs keeps it; builds on
// the host so the sign-in sequences can be tested).
#[cfg(any(target_os = "android", test))]
pub mod token_file;
// A scope-owned temporary folder for the native tests.
#[cfg(test)]
pub(crate) mod test_dir;
pub mod track_follow;
pub mod trail;
pub mod turn;
// 051 G2: Up next by itself, Still watching?, the sleep timer.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod turn_web;
pub mod unattended;
pub mod wait;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod xr_web;
// 025: Android TV sign-in logic (backoff, QuickConnect steps); no I/O, builds everywhere.
pub use pharos_client::tv_auth;
// 025: the Android TV app's page rules (history, proxy, bridge); no I/O.
pub mod tv_page;
// The episode turn as the Android TV page runs it (B1412); no I/O.
pub mod tv_turn;
pub mod versions;
pub mod views;
pub mod visualiser;
mod visualiser_run;
pub mod watch_link;
pub mod watch_view;
pub mod whats_new;
