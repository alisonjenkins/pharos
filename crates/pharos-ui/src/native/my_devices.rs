//! Settings → Devices, "Your devices": the devices the user is signed in on,
//! each with the app it signed in from, when it was last used, and its
//! sound-format toggles (T130, ADR-0095). The person holding a device knows
//! when a format plays badly on it, so they turn it off here themselves; an
//! admin can do the same for any device in Manage → Devices. Each device but
//! this one has Sign out, which asks first, and "Sign out everywhere else"
//! does them all (051 FR-801/802, ADR-0169). Pure, so it renders under
//! `dioxus-ssr`.

use std::collections::BTreeSet;

use dioxus::prelude::*;
use pharos_client::api::MyDevice;

use crate::client::DeviceEntry;
use crate::views::admin::DeviceSoundFormats;

/// What the section shows while its list loads, once it has, or when it failed.
#[derive(Debug, Clone, PartialEq)]
pub enum MyDevicesState {
    Loading,
    Loaded(Vec<MyDevice>),
    Failed(String),
}

/// The toggles' view of a device.
fn entry(d: &MyDevice) -> DeviceEntry {
    DeviceEntry {
        id: d.id.clone(),
        name: d.name.clone(),
        no_direct_play_audio_codecs: d.converted_audio.clone(),
        ..Default::default()
    }
}

/// `devices` with `device_id`'s list replaced by `codecs`, as stored.
pub fn with_saved(
    mut devices: Vec<MyDevice>,
    device_id: &str,
    codecs: Vec<String>,
) -> Vec<MyDevice> {
    if let Some(d) = devices.iter_mut().find(|d| d.id == device_id) {
        d.converted_audio = codecs;
    }
    devices
}

/// When a device was last used, in words, from `now_ms`. Stamps lag by up
/// to five minutes, so anything within ten reads as just now. Empty for a
/// server that does not say (0).
pub fn last_used_label(now_ms: i64, at_ms: i64) -> String {
    if at_ms <= 0 {
        return String::new();
    }
    let mins = (now_ms - at_ms).max(0) / 60_000;
    let hours = mins / 60;
    let days = hours / 24;
    match () {
        _ if mins < 10 => "Used just now".to_owned(),
        _ if mins < 60 => format!("Used {mins} minutes ago"),
        _ if hours == 1 => "Used an hour ago".to_owned(),
        _ if hours < 24 => format!("Used {hours} hours ago"),
        _ if days == 1 => "Used yesterday".to_owned(),
        _ if days < 31 => format!("Used {days} days ago"),
        _ => "Used over a month ago".to_owned(),
    }
}

/// The line under a device's name: its app (when the name is not already
/// the app) and its last use.
fn detail_line(d: &MyDevice, now_ms: i64) -> String {
    let used = last_used_label(now_ms, d.last_used_at_ms);
    let app = if d.app.is_empty() || d.app == d.name {
        ""
    } else {
        d.app.as_str()
    };
    match (app.is_empty(), used.is_empty()) {
        (true, _) => used,
        (false, true) => app.to_owned(),
        (false, false) => format!("{app} · {used}"),
    }
}

/// What a Sign out press is waiting on.
const EVERYWHERE_ELSE: &str = "\u{0}everywhere-else";

/// The section: one row per device, this one first and marked. `saving`
/// holds the devices whose save is in flight; their toggles wait. A toggle
/// hands `on_change` the device and its whole new list. Sign out asks first
/// in the row, then hands `on_sign_out` the device; "Sign out everywhere
/// else" asks first, then calls `on_sign_out_others`. `signing_out` holds
/// the buttons while a sign-out is on its way.
#[component]
pub fn MyDevicesView(
    state: MyDevicesState,
    saving: BTreeSet<String>,
    problem: Option<String>,
    on_change: EventHandler<(String, Vec<String>)>,
    #[props(default)] now_ms: i64,
    #[props(default)] signing_out: bool,
    #[props(default)] notice: Option<String>,
    #[props(default)] on_sign_out: EventHandler<String>,
    #[props(default)] on_sign_out_others: EventHandler<()>,
) -> Element {
    let mut confirming = use_signal(|| None::<String>);
    let mut devices = match &state {
        MyDevicesState::Loaded(d) => d.clone(),
        _ => Vec::new(),
    };
    // This device first, the rest as served (most recently used first).
    devices.sort_by_key(|d| !d.current);
    let others = devices.iter().filter(|d| !d.current).count();
    rsx! {
        section { class: "pharos-settings-page pharos-my-devices",
            // Where focus goes once a confirmed sign-out takes the pressed
            // button (and then its row) away.
            h2 { id: HEADING_ID, tabindex: "-1", "Your devices" }
            p { class: "pharos-settings-lede",
                "These are the devices signed in to your account. Sign out any you don't recognise or no longer use. "
                "If a device plays a sound format out of sync or not at all, turn it off here. "
                "Pharos then converts that format for the device instead of sending it as it is."
            }
            match &state {
                MyDevicesState::Loading => rsx! { p { class: "pharos-notice", role: "status", "Loading your devices…" } },
                MyDevicesState::Failed(text) => rsx! { p { class: "pharos-error", role: "alert", "{text}" } },
                MyDevicesState::Loaded(_) if devices.is_empty() => rsx! {
                    p { class: "pharos-empty", "You are not signed in on any device." }
                },
                MyDevicesState::Loaded(_) => rsx! {
                    ul { class: "pharos-settings-group pharos-my-devices-list",
                        for d in devices.iter() {
                            li { key: "{d.id}", class: "pharos-setting pharos-my-device",
                                div { class: "pharos-my-device-head",
                                    div { class: "pharos-my-device-text",
                                        p { class: "pharos-setting-name pharos-my-device-name",
                                            "{d.name}"
                                            if d.current {
                                                span { class: "pharos-my-device-current", " (this device)" }
                                            }
                                        }
                                        if !detail_line(d, now_ms).is_empty() {
                                            p { class: "pharos-setting-help pharos-my-device-detail", "{detail_line(d, now_ms)}" }
                                        }
                                    }
                                    if !d.current {
                                        div { class: "pharos-my-device-actions",
                                            if confirming().as_deref() == Some(d.id.as_str()) {
                                                button {
                                                    r#type: "button",
                                                    id: "my-device-keep-{d.id}",
                                                    onclick: {
                                                        let id = d.id.clone();
                                                        move |_| {
                                                            confirming.set(None);
                                                            crate::native::focus_after_render(format!("my-device-sign-out-{id}"));
                                                        }
                                                    },
                                                    "Keep signed in"
                                                }
                                                button {
                                                    r#type: "button",
                                                    class: "pharos-danger is-strong",
                                                    disabled: signing_out,
                                                    onclick: {
                                                        let id = d.id.clone();
                                                        move |_| {
                                                            confirming.set(None);
                                                            crate::native::focus_after_render(HEADING_ID.to_owned());
                                                            on_sign_out.call(id.clone());
                                                        }
                                                    },
                                                    "Sign out {d.name}"
                                                }
                                            } else {
                                                button {
                                                    r#type: "button",
                                                    id: "my-device-sign-out-{d.id}",
                                                    class: "pharos-danger",
                                                    disabled: signing_out,
                                                    onclick: {
                                                        let id = d.id.clone();
                                                        move |_| {
                                                            confirming.set(Some(id.clone()));
                                                            crate::native::focus_after_render(format!("my-device-keep-{id}"));
                                                        }
                                                    },
                                                    "Sign out"
                                                }
                                            }
                                        }
                                    }
                                }
                                DeviceSoundFormats {
                                    device: entry(d),
                                    busy: saving.contains(&d.id),
                                    on_change: {
                                        let id = d.id.clone();
                                        move |codecs| on_change.call((id.clone(), codecs))
                                    },
                                }
                            }
                        }
                    }
                    if others > 1 {
                        div { class: "pharos-my-devices-all",
                            if confirming().as_deref() == Some(EVERYWHERE_ELSE) {
                                p { class: "pharos-setting-help",
                                    {everywhere_else_warning(others)}
                                }
                                button {
                                    r#type: "button",
                                    id: "my-devices-keep-all",
                                    onclick: move |_| {
                                        confirming.set(None);
                                        crate::native::focus_after_render("my-devices-sign-out-all".to_owned());
                                    },
                                    "Keep them signed in"
                                }
                                button {
                                    r#type: "button",
                                    class: "pharos-danger is-strong",
                                    disabled: signing_out,
                                    onclick: move |_| {
                                        confirming.set(None);
                                        crate::native::focus_after_render(HEADING_ID.to_owned());
                                        on_sign_out_others.call(());
                                    },
                                    "Sign out {others} devices"
                                }
                            } else {
                                button {
                                    r#type: "button",
                                    id: "my-devices-sign-out-all",
                                    class: "pharos-danger",
                                    disabled: signing_out,
                                    onclick: move |_| {
                                        confirming.set(Some(EVERYWHERE_ELSE.to_owned()));
                                        crate::native::focus_after_render("my-devices-keep-all".to_owned());
                                    },
                                    "Sign out everywhere else"
                                }
                            }
                        }
                    }
                },
            }
            if let Some(text) = notice {
                p { class: "pharos-notice", role: "status", "{text}" }
            }
            if let Some(text) = problem {
                p { class: "pharos-error", role: "alert", "{text}" }
            }
        }
    }
}

/// The Devices heading's id: focus lands there after a confirmed sign-out.
pub const HEADING_ID: &str = "my-devices-heading";

/// `devices` without `device_id`, as a successful Sign out leaves the list.
pub fn without(devices: Vec<MyDevice>, device_id: &str) -> Vec<MyDevice> {
    devices.into_iter().filter(|d| d.id != device_id).collect()
}

/// `devices` with only this one left, as a successful "Sign out everywhere
/// else" leaves the list.
pub fn only_current(devices: Vec<MyDevice>) -> Vec<MyDevice> {
    devices.into_iter().filter(|d| d.current).collect()
}

/// What "Sign out everywhere else" asks before it goes (051 FR-802). It
/// names casts too: a cast's playback credential belongs to no listed
/// device, and the sign-out ends it (CR on batch #1618).
fn everywhere_else_warning(others: usize) -> String {
    format!(
        "Sign out of {others} other devices? Each will ask for a password the next time it is used, and anything this account is casting to a TV stops. This device stays signed in."
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn everywhere_else_leaves_only_this_device() {
        let left = only_current(vec![
            device("a", false, &[]),
            device("b", true, &[]),
            device("c", false, &[]),
        ]);
        assert_eq!(
            left.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["b"]
        );
    }

    fn device(id: &str, current: bool, converted: &[&str]) -> MyDevice {
        MyDevice {
            id: id.into(),
            name: id.to_uppercase(),
            current,
            converted_audio: converted.iter().map(|c| (*c).to_string()).collect(),
            ..Default::default()
        }
    }

    fn render(state: MyDevicesState, saving: &[&str]) -> String {
        let saving: BTreeSet<String> = saving.iter().map(|s| (*s).to_string()).collect();
        let mut dom = VirtualDom::new_with_props(
            |p: (MyDevicesState, BTreeSet<String>)| {
                rsx! {
                    MyDevicesView { state: p.0, saving: p.1, problem: None, on_change: |_| {} }
                }
            },
            (state, saving),
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn this_device_comes_first_with_its_formats_pressed() {
        let html = render(
            MyDevicesState::Loaded(vec![
                device("phone", false, &[]),
                device("tv", true, &["eac3"]),
            ]),
            &[],
        );
        let tv = html.find("TV").expect("tv listed");
        let phone = html.find("PHONE").expect("phone listed");
        assert!(tv < phone, "this device first: {html}");
        assert!(html.contains("(this device)"), "{html}");
        assert_eq!(html.matches(r#"aria-pressed="true""#).count(), 1, "{html}");
    }

    #[test]
    fn a_device_being_saved_has_its_toggles_disabled() {
        let html = render(
            MyDevicesState::Loaded(vec![device("tv", true, &[]), device("phone", false, &[])]),
            &["tv"],
        );
        assert_eq!(html.matches("disabled").count(), 4, "{html}");
    }

    #[test]
    fn loading_failure_and_no_devices_say_so() {
        assert!(render(MyDevicesState::Loading, &[]).contains("Loading your devices"));
        assert!(render(MyDevicesState::Failed("down".into()), &[]).contains("down"));
        assert!(
            render(MyDevicesState::Loaded(Vec::new()), &[]).contains("not signed in on any device")
        );
    }

    /// 051 FR-801/802: each row names its app and last use, every device
    /// but this one has Sign out, and "everywhere else" shows only when
    /// there is more than one other.
    #[test]
    fn other_devices_have_sign_out_and_say_what_and_when() {
        let now = 1_800_000_000_000;
        let mut tv = device("tv", true, &[]);
        tv.app = "Pharos app on Android TV".into();
        tv.last_used_at_ms = now;
        let mut phone = device("phone", false, &[]);
        phone.app = "Chrome on Android".into();
        phone.last_used_at_ms = now - 3 * 3_600_000;
        let mut laptop = device("laptop", false, &[]);
        laptop.last_used_at_ms = now - 2 * 86_400_000;
        let render_at = |devices: Vec<MyDevice>| {
            let mut dom = VirtualDom::new_with_props(
                |p: (Vec<MyDevice>, i64)| {
                    rsx! {
                        MyDevicesView {
                            state: MyDevicesState::Loaded(p.0),
                            saving: BTreeSet::new(),
                            problem: None,
                            on_change: |_| {},
                            now_ms: p.1,
                        }
                    }
                },
                (devices, now),
            );
            dom.rebuild_in_place();
            dioxus_ssr::render(&dom)
        };
        let html = render_at(vec![tv.clone(), phone.clone(), laptop]);
        assert!(
            html.contains("Chrome on Android · Used 3 hours ago"),
            "{html}"
        );
        assert!(html.contains("Used 2 days ago"), "{html}");
        assert!(
            html.contains("Pharos app on Android TV · Used just now"),
            "{html}"
        );
        assert!(
            !html.contains("my-device-sign-out-tv"),
            "no Sign out for this device: {html}"
        );
        assert!(html.contains("my-device-sign-out-phone"), "{html}");
        assert!(html.contains("my-device-sign-out-laptop"), "{html}");
        assert!(html.contains("Sign out everywhere else"), "{html}");
        assert!(
            everywhere_else_warning(2).contains("casting to a TV stops"),
            "the confirm names casts"
        );
        let html = render_at(vec![tv, phone]);
        assert!(
            !html.contains("Sign out everywhere else"),
            "one other is its own button: {html}"
        );
    }

    #[test]
    fn last_used_reads_in_words() {
        let now = 10_000_000_000;
        let ago = |ms: i64| last_used_label(now, now - ms);
        assert_eq!(ago(0), "Used just now");
        assert_eq!(ago(9 * 60_000), "Used just now");
        assert_eq!(ago(25 * 60_000), "Used 25 minutes ago");
        assert_eq!(ago(61 * 60_000), "Used an hour ago");
        assert_eq!(ago(5 * 3_600_000), "Used 5 hours ago");
        assert_eq!(ago(30 * 3_600_000), "Used yesterday");
        assert_eq!(ago(4 * 86_400_000), "Used 4 days ago");
        assert_eq!(ago(90 * 86_400_000), "Used over a month ago");
        assert_eq!(last_used_label(now, 0), "", "an older server says nothing");
    }

    #[test]
    fn a_signed_out_device_leaves_the_list() {
        let after = without(
            vec![device("tv", true, &[]), device("phone", false, &[])],
            "phone",
        );
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, "tv");
    }

    #[test]
    fn a_saved_list_replaces_that_device_only() {
        let after = with_saved(
            vec![device("tv", true, &[]), device("phone", false, &["dts"])],
            "tv",
            vec!["eac3".into()],
        );
        assert_eq!(after[0].converted_audio, ["eac3"]);
        assert_eq!(after[1].converted_audio, ["dts"]);
    }
}
