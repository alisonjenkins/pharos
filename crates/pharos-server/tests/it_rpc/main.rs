//! Spec 017: the pharos-native Cap'n Proto API. One binary for the group
//! (CLAUDE.md). Most tests drive the transport-independent dispatch
//! (`rpc::bootstrap_client`) in-thread; `connect.rs` covers the WebSocket
//! upgrade itself.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/store_calls.rs"]
mod store_calls;

mod annotations;
mod annotations_rest;
mod avatar;
mod bootstrap;
mod client;
mod client_api;
mod client_group;
mod connect;
mod connection_close;
mod damage;
mod detail_subtitle_scripts;
mod events;
mod gate;
mod group;
mod guest_pass;
mod guest_route_walk;
mod languages;
mod library;
mod limits;
mod login;
mod lyrics;
mod lyrics_flag;
mod manage_token;
mod media_token;
mod mix;
mod my_devices;
mod offline_progress;
mod password;
mod person;
mod playback;
mod playlists;
mod prefs;
mod quick_connect;
mod read_position;
mod reader_passwords;
mod report;
mod resume_position;
mod revocation;
mod revocation_sites;
mod session;
mod sign_out_devices;
mod styled_track;
mod subtitle_timing;
mod telemetry;
mod traffic;
mod user_data;
