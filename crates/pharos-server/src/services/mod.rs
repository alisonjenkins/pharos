//! Domain services shared by the Jellyfin and pharos-native wire layers
//! (V172, research R5). Each takes typed inputs and returns domain types; a
//! wire layer only parses, calls one of these, and encodes.

pub mod access;
pub mod annotations;
pub mod auth;
pub mod devices;
pub mod events;
pub mod extras;
pub mod font_subset;
pub mod group_seen;
pub mod guest_pass;
pub mod languages;
pub mod library;
pub mod lyrics;
pub mod metadata_edit;
pub mod metadata_text;
pub mod mix;
pub mod offline_progress;
pub mod person;
pub mod play_holds;
pub mod play_state;
pub mod playback;
pub mod playlists;
pub mod reader_password;
pub mod search;
pub mod segments;
pub mod track_settings;
pub mod user_config;
pub mod user_data;
pub mod watch;
