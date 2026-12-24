//! Links the phone app opens (spec 051 FR-603, ADR 0172).
//!
//! A verified App Link to the server lands on the generated, invisible
//! `PharosLinkActivity`. It keeps the link for the UI and brings the app's
//! own activity forward, then finishes. It is not an intent filter on the
//! UI's activity: that activity is recreated dark (B1323) and has no
//! `onNewIntent` to hear a second link.
//!
//! What becomes of the link (open the page, or send it to a browser) is the
//! UI's call (`pharos_ui::native::link_in`), so here only its shape is
//! checked: an `https` URL under the app's mount.

use super::*;

/// The UI's activity, as dx names it.
const MAIN_ACTIVITY: &str = "dev.dioxus.main.MainActivity";

/// `Intent.FLAG_ACTIVITY_NEW_TASK`.
const FLAG_ACTIVITY_NEW_TASK: i32 = 0x1000_0000;
/// `Intent.FLAG_ACTIVITY_REORDER_TO_FRONT`: the running UI comes forward
/// instead of a second copy starting on top of it.
const FLAG_ACTIVITY_REORDER_TO_FRONT: i32 = 0x0002_0000;

/// The latest link, until the UI takes it.
static PENDING: Mutex<Option<String>> = Mutex::new(None);

/// The link the app was last opened with, taken so it is acted on once.
pub fn take_link() -> Option<String> {
    PENDING.lock().ok()?.take()
}

/// Whether `url` has the shape of a link this app was built to open; the
/// reason names what was wrong with it.
fn admit(url: &str) -> Result<(), &'static str> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err("not_https");
    };
    let path = rest.find('/').map_or("", |at| &rest[at..]);
    if !path.to_ascii_lowercase().starts_with("/ui/") {
        return Err("outside_app");
    }
    Ok(())
}

/// Brings the UI's activity forward from `activity`.
fn bring_main_forward(env: &mut Env, activity: &JObject) -> R<()> {
    let package = env
        .call_method(
            activity,
            jni::jni_str!("getPackageName"),
            jni::jni_sig!("()Ljava/lang/String;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(jerr("getPackageName"))?;
    let intent = env
        .new_object(
            jni::jni_str!("android/content/Intent"),
            jni::jni_sig!("()V"),
            &[],
        )
        .map_err(jerr("Intent"))?;
    let class = JObject::from(env.new_string(MAIN_ACTIVITY).map_err(jerr("class name"))?);
    env.call_method(
        &intent,
        jni::jni_str!("setClassName"),
        jni::jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;"),
        &[JValue::Object(&package), JValue::Object(&class)],
    )
    .map_err(jerr("Intent.setClassName"))?;
    env.call_method(
        &intent,
        jni::jni_str!("addFlags"),
        jni::jni_sig!("(I)Landroid/content/Intent;"),
        &[JValue::Int(
            FLAG_ACTIVITY_NEW_TASK | FLAG_ACTIVITY_REORDER_TO_FRONT,
        )],
    )
    .map_err(jerr("Intent.addFlags"))?;
    env.call_method(
        activity,
        jni::jni_str!("startActivity"),
        jni::jni_sig!("(Landroid/content/Intent;)V"),
        &[JValue::Object(&intent)],
    )
    .map_err(jerr("startActivity"))?;
    Ok(())
}

/// Opens `url` in a browser from `ctx`, never in this app: a selector for
/// the browser category keeps the verified link from coming straight back
/// (FR-603's signed-out fallback).
pub fn open_in_browser(env: &mut Env, ctx: &JObject, url: &str) -> R<()> {
    let action = JObject::from(
        env.new_string("android.intent.action.VIEW")
            .map_err(jerr("action"))?,
    );
    let text = JObject::from(env.new_string(url).map_err(jerr("url"))?);
    let uri = env
        .call_static_method(
            jni::jni_str!("android/net/Uri"),
            jni::jni_str!("parse"),
            jni::jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"),
            &[JValue::Object(&text)],
        )
        .and_then(|v| v.l())
        .map_err(jerr("Uri.parse"))?;
    let intent = env
        .new_object(
            jni::jni_str!("android/content/Intent"),
            jni::jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"),
            &[JValue::Object(&action), JValue::Object(&uri)],
        )
        .map_err(jerr("Intent"))?;
    // A plain MAIN + APP_BROWSER intent as the selector: Android resolves the
    // selector to a browser and hands it the VIEW intent above.
    let main = JObject::from(
        env.new_string("android.intent.action.MAIN")
            .map_err(jerr("main action"))?,
    );
    let selector = env
        .new_object(
            jni::jni_str!("android/content/Intent"),
            jni::jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&main)],
        )
        .map_err(jerr("selector Intent"))?;
    let browser = JObject::from(
        env.new_string("android.intent.category.APP_BROWSER")
            .map_err(jerr("browser category"))?,
    );
    env.call_method(
        &selector,
        jni::jni_str!("addCategory"),
        jni::jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"),
        &[JValue::Object(&browser)],
    )
    .map_err(jerr("Intent.addCategory"))?;
    env.call_method(
        &intent,
        jni::jni_str!("setSelector"),
        jni::jni_sig!("(Landroid/content/Intent;)V"),
        &[JValue::Object(&selector)],
    )
    .map_err(jerr("Intent.setSelector"))?;
    env.call_method(
        &intent,
        jni::jni_str!("addFlags"),
        jni::jni_sig!("(I)Landroid/content/Intent;"),
        &[JValue::Int(FLAG_ACTIVITY_NEW_TASK)],
    )
    .map_err(jerr("Intent.addFlags"))?;
    env.call_method(
        ctx,
        jni::jni_str!("startActivity"),
        jni::jni_sig!("(Landroid/content/Intent;)V"),
        &[JValue::Object(&intent)],
    )
    .map_err(jerr("startActivity"))?;
    Ok(())
}

/// A verified link to the server arrives here. It keeps the link, brings
/// the UI forward to act on it, and finishes either way.
#[no_mangle]
pub extern "system" fn Java_com_alisonjenkins_pharos_auto_PharosLinkActivity_nativeOnCreate<'l>(
    mut env: EnvUnowned<'l>,
    this: JObject<'l>,
    _saved: JObject<'l>,
) {
    guarded_native(&mut env, "link activity", (), |env| {
        let opened = keep_and_forward(env, &this);
        if let Err(e) = &opened {
            log(&format!(
                "ui_action link_opened from=intent verdict=failed reason={e}"
            ));
        }
        env.call_method(&this, jni::jni_str!("finish"), jni::jni_sig!("()V"), &[])
            .map_err(jerr("finish"))?;
        Ok(())
    })
}

fn keep_and_forward(env: &mut Env, this: &JObject) -> R<()> {
    let intent = env
        .call_method(
            this,
            jni::jni_str!("getIntent"),
            jni::jni_sig!("()Landroid/content/Intent;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(jerr("getIntent"))?;
    let data = env
        .call_method(
            &intent,
            jni::jni_str!("getDataString"),
            jni::jni_sig!("()Ljava/lang/String;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(jerr("getDataString"))?;
    let url = string(env, &data)?;
    if let Err(reason) = admit(&url) {
        // The scheme and length, not the link: an invite lets its holder in.
        let scheme = url.split(':').next().unwrap_or_default();
        return Err(format!("{reason} scheme={scheme} len={}", url.len()));
    }
    *PENDING
        .lock()
        .map_err(|_| "link mutex poisoned".to_owned())? = Some(url);
    bring_main_forward(env, this)?;
    log("ui_action link_opened from=intent verdict=forwarded reason=kept_for_ui");
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn only_https_links_under_the_mount_are_kept() {
        assert_eq!(admit("https://media.example/ui/together/abc"), Ok(()));
        assert_eq!(admit("https://media.example/UI/title/12?t=3"), Ok(()));
        assert_eq!(
            admit("http://media.example/ui/together/abc"),
            Err("not_https")
        );
        assert_eq!(admit("intent://x"), Err("not_https"));
        assert_eq!(admit("https://media.example/web/"), Err("outside_app"));
        assert_eq!(admit("https://media.example"), Err("outside_app"));
        assert_eq!(admit(""), Err("not_https"));
    }

    #[test]
    fn a_link_is_taken_once() {
        *PENDING.lock().unwrap() = Some("https://media.example/ui/".into());
        assert_eq!(take_link().as_deref(), Some("https://media.example/ui/"));
        assert_eq!(take_link(), None);
    }
}
