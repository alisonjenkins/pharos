//! T012: a `$secret` param or result never reaches a log line or span, even
//! with the interface at debug. Disarm check: with `redact::is_secret`
//! returning false, every test here fails.

use std::collections::BTreeSet;
use std::future::Future;
use std::rc::Rc;

use capnp::introspect::{Introspect, TypeVariant};
use capnp::schema::StructSchema;
use pharos_api::pharos_capnp::{
    bootstrap, membership, playback, playback_grant, session, telemetry, telemetry_event,
    user_data, AnnotationKind, EventKind, Level,
};
use pharos_api::redact::{is_secret, REDACTED};
use pharos_api::server::{self, SECRET_METHODS};
use pharos_api::Connection;

use crate::support::{block_on, fill_ctx, observe, Observed};

const PASSWORD: &str = "hunter2-password-secret";
const NEW_PASSWORD: &str = "correct-horse-new-secret";
const DEVICE_TOKEN: &str = "devtok-0123456789-secret";
const QC_SECRET: &str = "qc-poll-secret-abcdef";
const FIELD_SECRET: &str = "clientfield-secret-xyz";
const MEDIA_TOKEN: &str = "mediatok-9876543210-secret";
const MANAGE_TOKEN: &str = "managetok-1357924680-secret";
const READER_PASSWORD: &str = "readerpw-abcdef-ghjk-secret";
const PLAY_SESSION: &str = "playsession-24680-secret";
const REPORT_NOTE: &str = "reportnote-secret-subtitles-vanished";
const REPORT_BUNDLE: &str = "{\"breadcrumbs\":[\"reportbundle-secret\"]}";
const ANNOTATION_NOTE: &str = "annotationnote-secret-my-own-words";
const ANNOTATION_QUOTE: &str = "annotationquote-secret-their-words";
const GUEST_LINK: &str = "/ui/guest#0123456789abcdef0123456789abcdef.guestlink-secret";

/// Echoes secrets back in its results so both directions are exercised.
struct Boot;

/// Answers `Membership.mintGuestPass` with a link, so its payload is logged.
struct MembershipBoot;

impl server::membership::Handler for MembershipBoot {
    fn mint_guest_pass(
        self: Rc<Self>,
        _params: membership::MintGuestPassParams,
        results: &mut membership::MintGuestPassResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        let mut minted = results.get().init_result().init_minted();
        minted.reborrow().init_pass().set_name("Sam");
        minted.set_link(GUEST_LINK);
        std::future::ready(Ok(()))
    }
}

/// Answers `Telemetry.submit` ok, so the call's payload is logged and the
/// coverage check sees it called.
struct TelemetryBoot;

/// Answers `PlaybackGrant.decision` with an error, so the call completes.
struct GrantBoot;

/// Answers `Playback.negotiate` with an error, so the call completes.
struct PlaybackBoot;

/// Answers `Session.changePassword` ok and `Session.mediaToken` and
/// `Session.manageToken` with a token, and `Session.createReaderPassword`
/// with a password, so every call's payload is logged.
struct SessionBoot;

/// Answers each `UserData` annotation call with an annotation carrying
/// `ANNOTATION_NOTE` and `ANNOTATION_QUOTE`, so results are exercised too.
struct UserDataBoot;

fn fill_annotation(mut a: pharos_api::pharos_capnp::annotation::Builder<'_>) {
    a.set_id(7);
    a.set_kind(AnnotationKind::Highlight);
    a.reborrow().init_place().set_locator("epub1:2:0");
    a.set_end_locator("epub1:2:9");
    a.set_quote(ANNOTATION_QUOTE);
    a.set_note(ANNOTATION_NOTE);
}

impl server::user_data::Handler for UserDataBoot {
    fn annotations(
        self: Rc<Self>,
        _params: user_data::AnnotationsParams,
        results: &mut user_data::AnnotationsResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        fill_annotation(results.get().init_result().init_annotations(1).get(0));
        std::future::ready(Ok(()))
    }

    fn add_annotation(
        self: Rc<Self>,
        _params: user_data::AddAnnotationParams,
        results: &mut user_data::AddAnnotationResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        fill_annotation(results.get().init_result().init_annotation());
        std::future::ready(Ok(()))
    }

    fn edit_annotation(
        self: Rc<Self>,
        _params: user_data::EditAnnotationParams,
        results: &mut user_data::EditAnnotationResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        fill_annotation(results.get().init_result().init_annotation());
        std::future::ready(Ok(()))
    }
}

impl server::session::Handler for SessionBoot {
    fn change_password(
        self: Rc<Self>,
        _params: session::ChangePasswordParams,
        results: &mut session::ChangePasswordResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results.get().init_result().set_ok(());
        std::future::ready(Ok(()))
    }

    fn media_token(
        self: Rc<Self>,
        _params: session::MediaTokenParams,
        results: &mut session::MediaTokenResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        let mut token = results.get().init_result().init_token();
        token.set_token(MEDIA_TOKEN);
        token.set_expires_at_ms(1);
        std::future::ready(Ok(()))
    }

    fn manage_token(
        self: Rc<Self>,
        _params: session::ManageTokenParams,
        results: &mut session::ManageTokenResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        let mut token = results.get().init_result().init_token();
        token.set_token(MANAGE_TOKEN);
        token.set_expires_at_ms(1);
        std::future::ready(Ok(()))
    }

    fn create_reader_password(
        self: Rc<Self>,
        _params: session::CreateReaderPasswordParams,
        results: &mut session::CreateReaderPasswordResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        let mut created = results.get().init_result().init_created();
        created.reborrow().init_listed().set_id("abcdef");
        created.set_password(READER_PASSWORD);
        created.set_opds_path("/opds/");
        std::future::ready(Ok(()))
    }
}

impl server::telemetry::Handler for TelemetryBoot {
    fn submit(
        self: Rc<Self>,
        _params: telemetry::SubmitParams,
        results: &mut telemetry::SubmitResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results.get().init_result().set_ok(());
        std::future::ready(Ok(()))
    }

    fn report(
        self: Rc<Self>,
        _params: telemetry::ReportParams,
        results: &mut telemetry::ReportResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results.get().init_result().set_report_id("ABCD-EFGH");
        std::future::ready(Ok(()))
    }

    fn list_reports(
        self: Rc<Self>,
        _params: telemetry::ListReportsParams,
        results: &mut telemetry::ListReportsResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        let mut row = results.get().init_result().init_reports(1).get(0);
        row.set_id("ABCD-EFGH");
        row.set_note(REPORT_NOTE);
        std::future::ready(Ok(()))
    }
}

impl server::playback_grant::Handler for GrantBoot {
    fn decision(
        self: Rc<Self>,
        _params: playback_grant::DecisionParams,
        results: &mut playback_grant::DecisionResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results
            .get()
            .init_result()
            .init_error()
            .set_reason("no grant");
        std::future::ready(Ok(()))
    }
}

impl server::playback::Handler for PlaybackBoot {
    fn negotiate(
        self: Rc<Self>,
        _params: playback::NegotiateParams,
        results: &mut playback::NegotiateResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results
            .get()
            .init_result()
            .init_error()
            .set_reason("no item");
        std::future::ready(Ok(()))
    }
}

impl server::bootstrap::Handler for Boot {
    fn submit_anonymous(
        self: Rc<Self>,
        _params: bootstrap::SubmitAnonymousParams,
        results: &mut bootstrap::SubmitAnonymousResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results.get().init_result().set_ok(());
        std::future::ready(Ok(()))
    }

    fn resume(
        self: Rc<Self>,
        _params: bootstrap::ResumeParams,
        results: &mut bootstrap::ResumeResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        let mut err = results.get().init_result().init_status().init_error();
        err.set_reason("token not recognised");
        err.get_kind().set_revoked(());
        std::future::ready(Ok(()))
    }

    fn login(
        self: Rc<Self>,
        _params: bootstrap::LoginParams,
        results: &mut bootstrap::LoginResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results
            .get()
            .init_result()
            .init_ok()
            .set_device_token(DEVICE_TOKEN);
        std::future::ready(Ok(()))
    }

    fn quick_connect_initiate(
        self: Rc<Self>,
        _params: bootstrap::QuickConnectInitiateParams,
        results: &mut bootstrap::QuickConnectInitiateResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        let mut pending = results.get().init_result().init_pending();
        pending.set_code("ABC123");
        pending.set_secret(QC_SECRET);
        std::future::ready(Ok(()))
    }

    fn quick_connect_poll(
        self: Rc<Self>,
        _params: bootstrap::QuickConnectPollParams,
        results: &mut bootstrap::QuickConnectPollResults,
    ) -> impl Future<Output = Result<(), capnp::Error>> {
        results
            .get()
            .init_result()
            .init_ok()
            .set_device_token(DEVICE_TOKEN);
        std::future::ready(Ok(()))
    }
}

/// One client event whose field value is `FIELD_SECRET`.
fn fill_event(mut e: telemetry_event::Builder<'_>) {
    e.set_kind(EventKind::PlaybackError);
    e.set_level(Level::Error);
    let mut field = e.init_fields(1).get(0);
    field.set_key("authorization");
    field.set_value(FIELD_SECRET);
}

/// Calls every `$secret` method once at debug level, with known secrets in.
fn call_all() -> Observed {
    let ((), o) = observe("pharos_api=debug", || {
        let client: bootstrap::Client = server::bootstrap::client(Boot, &Connection::new());
        block_on(async move {
            let mut r = client.resume_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_device_token(DEVICE_TOKEN);
            r.send().promise.await.unwrap();

            let mut r = client.login_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_name("alice");
            r.get().set_password(PASSWORD);
            r.send().promise.await.unwrap();

            let mut r = client.quick_connect_initiate_request();
            fill_ctx(r.get().init_ctx());
            r.send().promise.await.unwrap();

            let mut r = client.quick_connect_poll_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_secret(QC_SECRET);
            r.send().promise.await.unwrap();

            let mut r = client.submit_anonymous_request();
            fill_ctx(r.get().init_ctx());
            fill_event(r.get().init_events(1).get(0));
            r.send().promise.await.unwrap();

            let tel: telemetry::Client =
                server::telemetry::client(TelemetryBoot, &Connection::new());
            let mut r = tel.submit_request();
            fill_ctx(r.get().init_ctx());
            fill_event(r.get().init_events(1).get(0));
            r.get().init_spans(0);
            r.send().promise.await.unwrap();

            let mut r = tel.report_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_note(REPORT_NOTE);
            r.get().set_bundle(REPORT_BUNDLE.as_bytes());
            r.send().promise.await.unwrap();

            // The note comes back in a listing too.
            let mut r = tel.list_reports_request();
            fill_ctx(r.get().init_ctx());
            r.send().promise.await.unwrap();

            let grant: playback_grant::Client =
                server::playback_grant::client(GrantBoot, &Connection::new());
            let mut r = grant.decision_request();
            fill_ctx(r.get().init_ctx());
            r.send().promise.await.unwrap();

            let play: playback::Client = server::playback::client(PlaybackBoot, &Connection::new());
            let mut r = play.negotiate_request();
            fill_ctx(r.get().init_ctx());
            r.get().init_resumes().set_value(PLAY_SESSION);
            r.send().promise.await.unwrap();

            let sess: session::Client = server::session::client(SessionBoot, &Connection::new());
            let mut r = sess.change_password_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_current(PASSWORD);
            r.get().set_new(NEW_PASSWORD);
            r.send().promise.await.unwrap();

            let mut r = sess.media_token_request();
            fill_ctx(r.get().init_ctx());
            r.send().promise.await.unwrap();

            let mut r = sess.manage_token_request();
            fill_ctx(r.get().init_ctx());
            r.send().promise.await.unwrap();

            let mut r = sess.create_reader_password_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_label("tablet");
            r.send().promise.await.unwrap();

            let ud: user_data::Client = server::user_data::client(UserDataBoot, &Connection::new());
            let mut r = ud.annotations_request();
            fill_ctx(r.get().init_ctx());
            r.get().init_id().set_real(1);
            r.send().promise.await.unwrap();

            let mut r = ud.add_annotation_request();
            fill_ctx(r.get().init_ctx());
            r.get().init_id().set_real(1);
            let mut new = r.get().init_annotation();
            new.set_kind(AnnotationKind::Highlight);
            new.reborrow().init_place().set_locator("epub1:2:0");
            new.set_quote(ANNOTATION_QUOTE);
            new.set_note(ANNOTATION_NOTE);
            r.send().promise.await.unwrap();

            let mut r = ud.edit_annotation_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_annotation_id(7);
            r.get().set_note(ANNOTATION_NOTE);
            r.send().promise.await.unwrap();

            let member: membership::Client =
                server::membership::client(MembershipBoot, &Connection::new());
            let mut r = member.mint_guest_pass_request();
            fill_ctx(r.get().init_ctx());
            r.get().set_name("Sam");
            r.send().promise.await.unwrap();
        });
    });
    o
}

/// Each method listed here is called by `call_all`. A `$secret` added to
/// another method fails this until the test calls it too.
const COVERED: [(&str, &str); 18] = [
    ("bootstrap", "resume"),
    ("bootstrap", "login"),
    ("bootstrap", "quick_connect_initiate"),
    ("bootstrap", "quick_connect_poll"),
    ("bootstrap", "submit_anonymous"),
    ("telemetry", "submit"),
    ("telemetry", "report"),
    ("telemetry", "list_reports"),
    ("playback", "negotiate"),
    ("playback_grant", "decision"),
    ("session", "change_password"),
    ("session", "media_token"),
    ("session", "manage_token"),
    ("session", "create_reader_password"),
    ("user_data", "annotations"),
    ("user_data", "add_annotation"),
    ("user_data", "edit_annotation"),
    ("membership", "mint_guest_pass"),
];

#[test]
fn every_secret_method_is_covered() {
    let generated: BTreeSet<_> = SECRET_METHODS.iter().copied().collect();
    let covered: BTreeSet<_> = COVERED.iter().copied().collect();
    assert_eq!(generated, covered);
}

#[test]
fn secrets_never_reach_logs_or_spans() {
    let o = call_all();
    for secret in [
        PASSWORD,
        NEW_PASSWORD,
        DEVICE_TOKEN,
        QC_SECRET,
        FIELD_SECRET,
        MEDIA_TOKEN,
        MANAGE_TOKEN,
        READER_PASSWORD,
        PLAY_SESSION,
        REPORT_NOTE,
        "reportbundle-secret",
        ANNOTATION_NOTE,
        ANNOTATION_QUOTE,
        "guestlink-secret",
    ] {
        assert!(
            !o.logs.contains(secret),
            "{secret} leaked into:\n{}",
            o.logs
        );
    }
    // Not vacuous: the payloads were logged, with the secrets masked, and
    // the non-secret values beside them are visible.
    let payloads: Vec<_> = o
        .lines()
        .into_iter()
        .filter(|l| l["fields"]["message"] == "rpc payload")
        .collect();
    assert_eq!(
        payloads.len(),
        36,
        "a request and a response per call:\n{}",
        o.logs
    );
    assert!(o.logs.contains(REDACTED));
    assert!(
        o.logs.contains("alice"),
        "non-secret param missing:\n{}",
        o.logs
    );
    assert!(
        o.logs.contains("ABC123"),
        "non-secret result missing:\n{}",
        o.logs
    );
}

fn fields_of(ty: capnp::introspect::Type) -> StructSchema {
    match ty.which() {
        TypeVariant::Struct(raw) => StructSchema::new(raw),
        other => panic!("not a struct: {other:?}"),
    }
}

#[test]
fn secret_annotation_is_read_from_the_schema() {
    let login = fields_of(<bootstrap::login_params::Owned as Introspect>::introspect());
    assert!(is_secret(login.get_field_by_name("password").unwrap()));
    assert!(!is_secret(login.get_field_by_name("name").unwrap()));
}

#[test]
fn both_passwords_of_a_password_change_are_secret() {
    let change = fields_of(<session::change_password_params::Owned as Introspect>::introspect());
    assert!(is_secret(change.get_field_by_name("current").unwrap()));
    assert!(is_secret(change.get_field_by_name("new").unwrap()));
    assert!(!is_secret(change.get_field_by_name("ctx").unwrap()));
}
