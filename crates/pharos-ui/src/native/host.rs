//! Host stand-in for [`web`](super): the same calls, answering as a browser
//! with no server would. Host builds only render the app under test.

// Mirrors the browser module's surface; some of it only the browser uses.
#![allow(dead_code)]

use pharos_client::api::{Capabilities, ClientEvent, NativeApi};
use pharos_client::CallInfo;

use super::machine::{Probe, SignInReply, SignOutReply};
use super::playback::{
    Engine, LibraryTransition, MediaState, OverlayEffect, PlaybackEngine, SubtitleSize,
};

const NO_BROWSER: &str = "the native app needs a browser";

pub struct Connection;

pub struct Open {
    pub conn: Connection,
    pub session: super::offline_video::Session<NativeApi>,
    pub server_schema: Option<u32>,
}

pub enum OpenError {
    NotOpened(Probe),
    NotSignedIn,
    /// The phone's: a refused token that could not be dropped. Never made
    /// here; the app's match is shared.
    #[allow(dead_code)]
    NotSignedInTokenKept,
    Resume(String),
}

pub async fn open(_call: &CallInfo) -> Result<Open, OpenError> {
    Err(OpenError::NotOpened(Probe::Failed(NO_BROWSER.into())))
}

pub async fn closed(_conn: &mut Connection) -> String {
    String::new()
}

pub async fn sign_in(_name: &str, _password: &str) -> SignInReply {
    SignInReply::Failed(NO_BROWSER.into())
}

pub async fn sign_out() -> SignOutReply {
    SignOutReply::Failed(NO_BROWSER.into())
}

pub async fn get_text(_url: &str) -> Result<String, (Option<u16>, String)> {
    Err((None, "no network on the host".into()))
}

/// `sleep_ms` below returns at once, so a loop that waits on it spins.
pub const SLEEP_IS_REAL: bool = false;

pub async fn sleep_ms(_ms: u32) {}

pub fn set_title(_title: &str) {}

pub fn current_path() -> String {
    "/".into()
}

pub fn push(_path: &str) {}

pub fn reload() {}

pub fn replace(_path: &str) {}

pub fn on_a_control(_evt: &dioxus::prelude::MouseEvent) -> bool {
    false
}

pub fn swallow_next_context_menu() {}

pub fn go_back() -> bool {
    false
}

pub struct EscapeWatch;

pub fn on_escape(_on_escape: impl FnMut() + 'static) -> EscapeWatch {
    EscapeWatch
}

pub struct BackWatch;

pub fn on_back(_on_back: impl FnMut() -> bool + 'static) -> BackWatch {
    BackWatch
}

pub struct PopState;

/// A reload loads the newer server's page.
pub fn can_reload() -> bool {
    true
}

/// The page draws its own mute button and volume slider.
pub fn owns_volume() -> bool {
    true
}

/// Quick Connect sign-in is the TV's: a browser has a keyboard.
pub fn offers_quick_connect() -> bool {
    false
}

/// FR-901: a page served by its server always knows it; only the phone and
/// TV apps choose one.
pub fn current_server() -> Option<String> {
    None
}

pub fn needs_server() -> bool {
    false
}

pub fn set_server(_server: Option<&str>) -> Result<(), String> {
    Err("this app's server is the page's own".to_owned())
}

pub fn change_server() -> Result<(), String> {
    Err("this app's server is the page's own".to_owned())
}

pub async fn quick_connect(
    _show_code: impl FnMut(String) + 'static,
) -> super::machine::SignInReply {
    super::machine::SignInReply::Failed("Quick Connect sign-in is the TV app's".into())
}

/// Artwork as the page already has it: same-origin with the server.
pub fn art_src(src: &str) -> String {
    src.to_owned()
}

pub struct BackAtRoot;

/// `timeupdate` reaches the player as a Dioxus event here.
pub struct TimeUpdates;

pub fn on_time_update(_on_tick: impl FnMut(&str) + 'static) -> TimeUpdates {
    TimeUpdates
}

/// The remote's Back at the first page (the Android TV app only): a browser
/// leaves the page itself.
pub fn on_back_at_root(_on_back: impl FnMut() -> bool + 'static) -> BackAtRoot {
    BackAtRoot
}

pub fn on_pop_state(_on_path: impl FnMut(String) + 'static) -> PopState {
    PopState
}

/// A link the app was opened with while running (the phone app only).
pub struct OpenedLink;

pub fn on_opened_link(_on_path: impl FnMut(String) + 'static) -> OpenedLink {
    OpenedLink
}

pub fn plays_hls() -> bool {
    false
}

pub fn has_mse() -> bool {
    false
}

/// The engine this platform plays `picked` with when it is not `picked`
/// itself, and why (B1366): none here.
pub fn hls_engine_used(_picked: Engine) -> Option<(Engine, &'static str)> {
    None
}

pub fn capabilities() -> Capabilities {
    Capabilities::default()
}

pub fn position_ms(_video_id: &str) -> u64 {
    0
}

pub fn ended(_video_id: &str) -> bool {
    false
}

pub fn has_data(_video_id: &str) -> bool {
    false
}

pub fn media_state(_video_id: &str) -> MediaState {
    MediaState::default()
}

pub fn seek_ms(_video_id: &str, _ms: u64) {}

pub fn toggle_play(_video_id: &str) {}

pub fn play(_video_id: &str) {}

pub fn autoplay_blocked() -> bool {
    false
}

pub fn pause(_video_id: &str) {}

pub fn set_rate(_video_id: &str, _rate: f64) {}

#[cfg(test)]
thread_local! {
    /// Every `set_speed` call on this thread, for tests to read.
    static SPEED_SETS: std::cell::RefCell<Vec<(String, f64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn set_speed(_video_id: &str, _rate: f64) {
    #[cfg(test)]
    SPEED_SETS.with(|s| s.borrow_mut().push((_video_id.to_owned(), _rate)));
}

/// The `set_speed` calls made on this thread since the last take.
#[cfg(test)]
pub fn take_speed_sets() -> Vec<(String, f64)> {
    SPEED_SETS.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

pub fn speed(_video_id: &str) -> f64 {
    1.0
}

pub fn unix_ms() -> i64 {
    0
}

pub fn set_volume(_video_id: &str, _volume: f64, _muted: bool) {}

pub fn show_text_track(_video_id: &str, _track_id: Option<&str>) {}

pub fn lift_cues_as_shown(_video_id: &str) {}

pub fn relift_cues(_video_id: &str) {}

/// Loads the text track without drawing it; nothing to load on the host.
pub fn hide_text_track(_video_id: &str, _track_id: &str) {}

/// The Rust subtitle driver's handle; the host has no canvas.
pub struct RustSubtitles;

pub async fn rust_subtitles(
    _video_id: &str,
    _vtt_url: &str,
    _report: std::rc::Rc<dyn Fn(super::subtitles::FallbackReason)>,
) -> Result<RustSubtitles, super::subtitles::FallbackReason> {
    Err(super::subtitles::FallbackReason::NoWebgl2)
}

pub fn set_subtitle_controls_visible(_visible: bool) {}

pub fn refresh_subtitle_delay(_video_id: &str) {}
pub fn set_subtitle_delay(_video_id: &str, _delay_ms: i64) {}

pub async fn video_metadata(_video_id: &str) {}

pub struct StyledSubtitles;

impl StyledSubtitles {
    /// The renderer's frame counters; the host draws nothing.
    pub fn frames(&self) -> Option<super::playback::RendererFrames> {
        None
    }
}

pub async fn styled_subtitles(
    _video_id: &str,
    _url: &str,
    _fonts: &[String],
    _report: std::rc::Rc<dyn Fn(Result<(), String>)>,
) -> Result<StyledSubtitles, String> {
    Err("no renderer on the host".into())
}

/// The video's dropped and total frame counts; the host has no video.
pub fn video_quality(_video_id: &str) -> Option<(u64, u64)> {
    None
}

pub fn page_visible() -> bool {
    true
}

pub fn buffered_to_ms(_id: &str) -> u64 {
    0
}

pub fn element_width(_id: &str) -> f64 {
    0.0
}

pub fn element_size(_id: &str) -> (f64, f64) {
    (0.0, 0.0)
}

pub fn viewport() -> (f64, f64) {
    (0.0, 0.0)
}

pub fn key_on_itself(_evt: &dioxus::prelude::KeyboardEvent, _class: &str) -> bool {
    false
}

pub fn on_a_button(_evt: &dioxus::prelude::PointerEvent) -> bool {
    false
}

pub fn capture_pointer(_evt: &dioxus::prelude::PointerEvent) {}

pub fn session_get(_key: &str) -> Result<Option<String>, String> {
    Ok(None)
}

pub fn session_set(_key: &str, _value: &str) -> Result<(), String> {
    Ok(())
}

pub fn toggle_fullscreen() {}

/// The test host draws the player as a browser would, Fullscreen button and
/// all.
pub fn fullscreen_supported() -> bool {
    true
}

pub fn page_origin() -> String {
    String::new()
}

pub fn can_share() -> bool {
    false
}

pub async fn share_link(_url: &str) -> super::together_view::ShareOutcome {
    super::together_view::ShareOutcome::Failed("no_share".into())
}

/// Where a link meant for another device starts: none on the host.
pub fn link_origin() -> String {
    String::new()
}

/// Only the browser opens the guest page (FR-902).
pub fn take_guest_fragment() -> Option<String> {
    None
}

pub async fn redeem_guest(_body: String) -> super::guest_page::RedeemReply {
    super::guest_page::RedeemReply::Failed("the guest page opens in a browser".to_owned())
}

pub async fn open_guest(
    _call: &pharos_client::CallInfo,
    _token: &str,
) -> Result<super::guest_page::GuestOpen, super::guest_page::OpenFailure> {
    Err(super::guest_page::OpenFailure::Failed(
        "the guest page opens in a browser".to_owned(),
    ))
}

pub async fn guest_playback_info(_item: &str, _token: &str, _body: &str) -> Result<String, String> {
    Err("the guest page opens in a browser".to_owned())
}

pub async fn copy_text(_text: &str) -> bool {
    false
}

/// No clipboard and no page address to share here: Copy link is not offered.
pub fn can_copy_links() -> bool {
    false
}

pub fn exit_page_fullscreen() {}

pub fn leave_fullscreen_on_escape() -> bool {
    false
}

pub fn escape_claimed() -> bool {
    false
}

pub fn pip_supported() -> bool {
    false
}

pub fn toggle_pip(_id: &str) {}

/// No WebXR here (spec 022 US3).
pub async fn vr_supported() -> bool {
    false
}

pub fn enter_vr(
    _id: &str,
    _packing: pharos_client::api::Stereo,
    _screen: (f64, f64),
    _on_select: std::rc::Rc<dyn Fn()>,
) {
}

pub fn exit_vr() {}

pub fn select_field(_id: &str) {}

pub fn focus_by_id(_id: &str) {}

pub fn stop_page_focus_watch() {}

pub fn focus_page_start(_main_id: &str) -> &'static str {
    "none"
}

pub fn focus_first_in(_within: &str) {}

pub fn focus_card(_within: &str, _to: &str, _keep: &str) {}

pub fn refocus_if_lost(_to: &str, _up_next_gone: bool) {}

pub fn focus_out_of(_within: &str, _to: &str) {}

pub struct KeyListener;

pub fn on_key(_on_key: impl FnMut(&str, bool, bool) -> bool + 'static) -> KeyListener {
    KeyListener
}

pub fn on_mode_key(_on_key: impl FnMut(&str) -> bool + 'static) -> KeyListener {
    KeyListener
}

pub fn move_focus(_dir: super::keymap::Dir) -> bool {
    false
}

pub fn activate_focused() -> bool {
    false
}

pub fn press_key_action(_name: &str) -> bool {
    false
}

pub fn step_tab(_step: i8) -> bool {
    false
}

pub fn focus_arrival(_id: &str) {}

pub fn focus_key_area(_name: &str) -> bool {
    false
}

pub fn forward_to_player(_key: &str) -> bool {
    false
}

pub fn key_action_shown(_name: &str) -> bool {
    true
}

pub fn key_tabs_shown() -> bool {
    true
}

pub fn key_area_shown(_name: &str) -> bool {
    true
}

pub fn focus_in_area(_name: &str) -> bool {
    false
}

pub fn dialog_open() -> bool {
    false
}

/// No page off the web: nothing to focus.
pub async fn focus_first_unless(_within: &str, _modal: &str) -> super::views::FocusTry {
    super::views::FocusTry::Missing
}

/// There is no page to make inert off the web.
pub struct ModalHold;

impl ModalHold {
    pub fn capture() -> Self {
        Self
    }

    pub fn engage(&mut self, _root: &str) {}
}

pub struct TrackSkips;

pub fn on_track_skip(
    _on_skip: impl FnMut(super::watch_view::Skip, &'static str) -> bool + 'static,
) -> TrackSkips {
    TrackSkips
}

pub fn offer_track_skips(_previous: bool, _next: bool) {}

/// The embedded WebView's user agent; the host build has none.
pub fn user_agent() -> String {
    String::new()
}

pub fn palette_keys() -> &'static str {
    "Ctrl+K"
}

pub fn now_ms() -> f64 {
    0.0
}

pub fn wall_clock_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

/// The hour and minute of `epoch_ms`, in UTC. Only tests render on the
/// host, and they have no locale to follow.
pub fn local_time(epoch_ms: f64) -> Option<String> {
    let minutes = (epoch_ms / 60_000.0) as u64;
    Some(format!("{:02}:{:02}", minutes / 60 % 24, minutes % 60))
}

pub fn spawn_detached(_fut: impl std::future::Future<Output = ()> + 'static) {}

/// The host has no DOM to observe.
pub struct SentinelWatch;

/// The host has no DOM; lazy art is left to the browser.
pub fn lead_lazy_art() {}

pub fn watch_sentinel(_ids: &[&str], _on_visible: impl FnMut() + 'static) -> Option<SentinelWatch> {
    None
}

pub struct ShiftWheel;

pub fn on_shift_wheel(_on_turn: impl FnMut(f64) + 'static) -> ShiftWheel {
    ShiftWheel
}

pub struct RailGestures;

pub fn rail_gestures() -> RailGestures {
    RailGestures
}

pub fn first_visible_tile() -> Option<u32> {
    None
}

pub fn tile_in_view(_at: u32) -> bool {
    false
}

pub fn scroll_to_tile(_at: u32) -> bool {
    false
}

pub fn scroll_y() -> Option<f64> {
    None
}

pub fn scroll_to_y(_y: f64) {}

pub fn step_radio(_step: i32) -> bool {
    false
}

pub fn scroll_to_top() {}

pub fn tile_top(_at: u32) -> Option<f64> {
    None
}

pub fn stage_arrival(_again: bool) {}

pub fn scroll_tile_to(_at: u32, _top: f64) -> bool {
    false
}

pub fn current_search() -> String {
    String::new()
}

pub struct ScrollWatch;

pub fn on_scroll_settled(_on_settled: impl FnMut() + 'static) -> ScrollWatch {
    ScrollWatch
}

/// The grid keeps every tile in the page here: only the TV keeps just the
/// rows near the screen (B1406).
pub const WINDOWED_GRID: bool = false;

pub struct GridViewWatch;

pub fn on_grid_view(_on_view: impl FnMut(super::grid_window::GridView) + 'static) -> GridViewWatch {
    GridViewWatch
}

pub fn grid_seq() -> u64 {
    0
}

pub fn measure_grid() {}

pub fn center_child(_id: &str, _at: u32) -> bool {
    false
}

pub fn reveal(_list: &str, _id: &str) {}

pub fn reveal_across(_selector: &str) {}

pub struct PageHide;

pub fn on_page_hide(_on_hide: impl FnMut() + 'static) -> PageHide {
    PageHide
}

pub struct PageLifecycle;

pub fn on_page_lifecycle(
    _on_hidden: impl FnMut() + 'static,
    _on_restored: impl FnMut() + 'static,
) -> PageLifecycle {
    PageLifecycle
}

pub async fn engine(_kind: Engine) -> Result<Box<dyn PlaybackEngine>, String> {
    Err(NO_BROWSER.into())
}

pub fn warn(message: &str) {
    eprintln!("{message}");
}

#[cfg(test)]
thread_local! {
    /// Every `info` line on this thread, for tests to read.
    static INFO_LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn info(_message: &str) {
    #[cfg(test)]
    INFO_LINES.with(|l| l.borrow_mut().push(_message.to_owned()));
}

/// The `info` lines logged on this thread since the last take.
#[cfg(test)]
pub fn take_info_lines() -> Vec<String> {
    INFO_LINES.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

/// No server to submit to on the host: client events are dropped.
pub fn install_telemetry(_api: &NativeApi) {}

pub fn report_event(event: ClientEvent) {
    super::report::record_event(&event);
}

/// The host sends no client events, so diagnostics are never opted in.
pub fn opted_in() -> bool {
    false
}

pub fn forget_opt_in() {}

pub async fn load_opted_in(_api: &NativeApi) -> Result<bool, String> {
    Ok(false)
}

pub async fn set_opted_in(_api: &NativeApi, _on: bool) -> Result<(), String> {
    Err("no server to store the choice on".to_owned())
}

#[cfg(test)]
thread_local! {
    /// The small store on this thread, so tests read back what was kept.
    static SMALL_STORE: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

pub fn stored_theme(_key: &str) -> Result<Option<String>, String> {
    #[cfg(test)]
    return Ok(SMALL_STORE.with(|s| s.borrow().get(_key).cloned()));
    #[cfg(not(test))]
    Ok(None)
}

pub fn apply_tokens(_declarations: &[(String, String)]) -> Result<(), String> {
    Ok(())
}

pub fn store_theme(_key: &str, _value: &str) -> Result<(), String> {
    #[cfg(test)]
    SMALL_STORE.with(|s| s.borrow_mut().insert(_key.to_owned(), _value.to_owned()));
    Ok(())
}

/// Whether a device token, not the stored preference, decides who is signed
/// in at a cold start. Only the phone and TV apps keep one.
pub const TOKEN_DECIDES_SIGN_IN: bool = false;

/// The user id kept with the device token; none where there is no token.
pub fn token_user() -> Result<Option<String>, String> {
    Ok(None)
}

/// The user kept with the device token `seen`; none where there is no token.
pub fn token_user_if(_seen: &str) -> Result<Option<String>, String> {
    Ok(None)
}

/// Drops an ended session's device token; there is none here.
pub fn forget_token_if(_seen: &str, _user: Option<&str>) -> super::offline_video::TokenEnd {
    super::offline_video::TokenEnd::Forgotten
}

/// Keeps `user` with the device token; nothing to do where there is none.
pub fn note_token_user(_user: &str, _seen: Option<&str>) -> Result<(), String> {
    Ok(())
}

pub fn apply_subtitle_size(_size: SubtitleSize) {}

pub fn apply_subtitle_look(look: super::subtitle_look::SubtitleLook) {
    super::subtitle_look::set_current(look);
}

pub fn apply_device(_device: super::playback::DeviceClass) {}

pub fn apply_library_transition(_fx: LibraryTransition) {}

/// No layer off the web: no turn begins.
pub fn turn_begin(_item: &str, _dir: super::turn::Direction) -> bool {
    false
}
pub fn turn_expect(_item: &str, _dir: super::turn::Direction) {}
pub fn turn_open(_item: &str) {}
pub fn turn_ready(_item: &str, _image: Option<&str>, _title: &str) {}
pub fn turn_cancel(_item: &str, _reason: &str) {}

pub fn apply_overlay_effect(_fx: OverlayEffect) {}

pub fn set_root_data(_name: &str, _value: Option<&str>) {}

pub fn prefers(_query: &str) -> bool {
    false
}

pub struct MediaWatch;

pub fn on_media_change(_query: &str, _on_change: impl FnMut() + 'static) -> MediaWatch {
    MediaWatch
}

pub fn download(_filename: &str, _mime: &str, _text: &str) -> Result<(), crate::theme::ThemeError> {
    Ok(())
}

pub async fn pick_file(
    _accept: &str,
    _max_bytes: usize,
) -> Result<Option<String>, crate::theme::ThemeError> {
    Ok(None)
}

pub async fn pick_picture(_max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    Ok(None)
}

/// No frames on the host: a render loop here waits forever.
pub async fn animation_frame() -> f64 {
    std::future::pending().await
}

pub fn user_activated() -> bool {
    false
}

pub fn theme_palette() -> crate::render::Palette {
    crate::render::Palette::default()
}

pub fn audio_tap(_media_id: &str) -> Result<Box<dyn super::visualiser::AudioTap>, String> {
    Err(NO_BROWSER.into())
}

/// Only the page itself reads the host's pushed frames.
pub fn host_frame_fresh() -> bool {
    false
}

pub fn media_sound(_id: &str) -> super::visualiser::Sound {
    super::visualiser::Sound::Paused
}

pub fn new_canvas(_host_id: &str, _canvas_id: &str) -> bool {
    false
}

pub fn media_playing(_id: &str) -> bool {
    false
}

pub fn resume_context(_id: &str) -> super::resume::ResumeContext {
    super::resume::ResumeContext::unavailable()
}

pub fn tap_peak(_id: &str) -> Option<f32> {
    None
}

pub fn tap_wake(_id: &str) -> super::resume::Wake {
    super::resume::Wake::None
}

pub fn wake_media_tap(_id: &str) {}

pub fn rest_tap(_id: &str) -> Option<String> {
    None
}

/// The host has no server: the in-memory groups.
pub type Groups = super::together::FakeGroups;

pub fn groups(_api: &NativeApi) -> Groups {
    Groups::default()
}

/// No screen to keep on (051 FR-206).
pub fn keep_screen_on(_reason: Option<&'static str>) {}
