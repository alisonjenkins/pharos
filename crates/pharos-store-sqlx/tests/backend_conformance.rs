//! Shared "backend conformance" suite: one sequential walk over EVERY
//! store trait's contract, run against both backends (SQLite always,
//! Postgres when `PHAROS_TEST_POSTGRES_URL` is set + the `postgres`
//! feature is enabled). Proves parity — the same assertions, genuinely
//! exercised against real queries on both engines, not just "it compiles".
//!
//! Kept ONE sequential test function (no parallel DB access within a run)
//! so failures are easy to localize to the exact operation that diverged.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use pharos_core::{
    collection_wire_id, genre_wire_id, person_wire_id, studio_wire_id, tag_wire_id,
    CollectionStore, DetectedSegment, EditTarget, EditableField, ExternalRatings, FailedLogins,
    FoldResume, GenreStore, LibraryKind, LibraryStore, LocalizedText, LockedFields, MediaId,
    MediaItem, MediaKind, MediaMetadata, MediaProbe, MediaQuery, MediaSegmentKind,
    MediaSegmentStore, MediaStore, MetadataEdit, MetadataEditStore, MetadataTranslationStore,
    PersistedSyncGroup, PersistedTranscodeSession, PersonKind, PersonRef, PersonStore,
    PlaylistStore, PreferenceStore, RatingsStore, RatingsTarget, SecretString, SeriesInfo,
    SeriesMetadata, SeriesMetadataStore, StudioStore, SubtitleCheckStore, SubtitleStyling,
    SubtitleStylingStore, SyncGroupStore, TagStore, TokenStore, TranscodeSessionStore,
    TranslationOwner, UserDataStore, UserId, UserItemData, UserPolicy, UserPrefStore, UserRecord,
    UserStore, SEGMENT_SCHEMA_VERSION,
};
use pharos_store_sqlx::RuntimeConfig;

/// A minimal-but-valid MediaItem satisfying every NOT NULL column, mirroring
/// the helper shape used by `tests/it_sqlite/media_query.rs`.
fn media_item(id: MediaId, title: &str) -> MediaItem {
    MediaItem {
        id,
        path: format!("/media/conformance/{id}.mkv").into(),
        title: title.into(),
        kind: MediaKind::Movie,
        book: None,
        probe: MediaProbe::default(),
        series: None,
        created_at: Some(1_700_000_000 + id as i64),
        metadata: MediaMetadata::default(),
        has_primary_art: false,
        art_version: 0,
        match_provider: None,
        match_external_id: None,
        match_source: None,
        match_confidence: None,
        metadata_refreshed_at: None,
        edition: None,
        locked: LockedFields::NONE,
        extra: None,
    }
}

fn user_record(name: &str) -> UserRecord {
    UserRecord {
        id: UserId::new(),
        name: name.into(),
        password_hash: SecretString::new("$argon2id$fake"),
        policy: UserPolicy::default(),
    }
}

/// `item` as `MediaStore::query_shallow` returns it: its stream and long
/// text fields empty.
fn shallow_of(mut item: MediaItem) -> MediaItem {
    item.probe.subtitle_tracks = Default::default();
    item.probe.audio_tracks = Default::default();
    item.probe.attachments = Default::default();
    item.probe.chapters = Default::default();
    item.probe.alternate_sources = Default::default();
    item.probe.synopsis = None;
    item.metadata.overview = None;
    item.metadata.tagline = None;
    item.metadata.provider_ids = Default::default();
    item.metadata.production_locations = Vec::new();
    item.metadata.trailers = Vec::new();
    item
}

/// Raw SQL against the backend under test, for a row state no store method
/// writes on its own (B1490: a claimable source on a never-claimed row).
type RawExec =
    Box<dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>;

async fn run_conformance<S>(store: S, exec: RawExec)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::TokenStore
        + pharos_core::UserDataStore
        + pharos_core::PreferenceStore
        + pharos_core::UserPrefStore
        + pharos_core::GenreStore
        + pharos_core::TagStore
        + pharos_core::PersonStore
        + pharos_core::StudioStore
        + pharos_core::CollectionStore
        + pharos_core::PlaylistStore
        + pharos_core::LibraryStore
        + pharos_core::TranscodeSessionStore
        + pharos_core::SyncGroupStore
        + pharos_core::SeriesMetadataStore
        + pharos_core::RatingsStore
        + pharos_core::MetadataTranslationStore
        + pharos_core::MediaSegmentStore
        + pharos_core::SubtitleStylingStore
        + pharos_core::SubtitleCheckStore
        + pharos_store_sqlx::ServerConfigStore
        + Clone
        + Send
        + Sync,
{
    // -----------------------------------------------------------------
    // 1. ServerConfigStore
    // -----------------------------------------------------------------
    let server_id_1 = store.load_or_create_server_id().await.unwrap();
    assert!(!server_id_1.is_empty());
    let server_id_2 = store.load_or_create_server_id().await.unwrap();
    assert_eq!(
        server_id_1, server_id_2,
        "server id must be stable across calls"
    );

    let secret_1 = store
        .load_or_create_secret("secret-a", &[1; 32])
        .await
        .unwrap();
    assert_eq!(secret_1, vec![1; 32]);
    let secret_2 = store
        .load_or_create_secret("secret-a", &[2; 32])
        .await
        .unwrap();
    assert_eq!(
        secret_2,
        vec![1; 32],
        "existing secret must win over a later fresh value"
    );
    let secret_other = store
        .load_or_create_secret("secret-b", &[3; 32])
        .await
        .unwrap();
    assert_eq!(secret_other, vec![3; 32]);

    let default_runtime = store.load_runtime_config().await.unwrap();
    assert_eq!(default_runtime, RuntimeConfig::default());
    let rc = RuntimeConfig {
        server_name: Some("Conformance Server".into()),
        login_disclaimer: Some("disclaimer text".into()),
        custom_css: Some("body{}".into()),
    };
    store.set_runtime_config(&rc).await.unwrap();
    let loaded_rc = store.load_runtime_config().await.unwrap();
    assert_eq!(loaded_rc, rc);

    assert!(store
        .load_named_config("nonexistent-key")
        .await
        .unwrap()
        .is_none());
    store
        .set_named_config("section-a", r#"{"k":"v"}"#)
        .await
        .unwrap();
    assert_eq!(
        store
            .load_named_config("section-a")
            .await
            .unwrap()
            .as_deref(),
        Some(r#"{"k":"v"}"#)
    );

    // -----------------------------------------------------------------
    // 2. UserStore
    // -----------------------------------------------------------------
    let user = user_record("conformance-user");
    let uid = user.id;
    UserStore::create(&store, user.clone()).await.unwrap();
    let got = UserStore::get(&store, uid).await.unwrap();
    assert_eq!(got.id, uid);
    assert_eq!(got.name, "conformance-user");
    assert!(!got.policy.admin);

    let listed = UserStore::list(&store).await.unwrap();
    assert!(listed.iter().any(|u| u.id == uid));

    UserStore::set_policy(
        &store,
        uid,
        UserPolicy {
            admin: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let got_admin = UserStore::get(&store, uid).await.unwrap();
    assert!(got_admin.policy.admin, "set_policy must flip admin flag");

    // T68 (V577): the failed-login counter counts up, resets, is per user,
    // and a missing user is an error rather than a silent no-op.
    assert_eq!(
        UserStore::record_failed_login(&store, uid).await.unwrap(),
        1
    );
    assert_eq!(
        UserStore::record_failed_login(&store, uid).await.unwrap(),
        2
    );
    UserStore::reset_failed_logins(&store, uid).await.unwrap();
    assert_eq!(
        UserStore::record_failed_login(&store, uid).await.unwrap(),
        1
    );
    UserStore::reset_failed_logins(&store, uid).await.unwrap();
    assert!(matches!(
        UserStore::record_failed_login(&store, UserId::new()).await,
        Err(pharos_core::AuthError::UserNotFound)
    ));
    assert!(matches!(
        UserStore::reset_failed_logins(&store, UserId::new()).await,
        Err(pharos_core::AuthError::UserNotFound)
    ));

    // disable_user sets only is_disabled: the rest of the stored policy
    // survives, it is idempotent, and a missing user is an error.
    UserStore::set_policy(
        &store,
        uid,
        UserPolicy {
            admin: true,
            max_active_sessions: 3,
            blocked_tags: vec!["kept".to_string()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    UserStore::disable_user(&store, uid).await.unwrap();
    UserStore::disable_user(&store, uid).await.unwrap();
    let disabled = UserStore::get(&store, uid).await.unwrap();
    assert!(
        disabled.policy.is_disabled,
        "disable_user must set the flag"
    );
    assert!(disabled.policy.admin);
    assert_eq!(disabled.policy.max_active_sessions, 3);
    assert_eq!(disabled.policy.blocked_tags, vec!["kept".to_string()]);
    assert!(matches!(
        UserStore::disable_user(&store, UserId::new()).await,
        Err(pharos_core::AuthError::UserNotFound)
    ));
    UserStore::set_policy(
        &store,
        uid,
        UserPolicy {
            admin: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // T68 (V579): the session count is distinct full-scope devices, minus the
    // one asked about; API keys and restricted tokens are not sessions.
    let capped = user_record("session-count-user");
    let cid = capped.id;
    UserStore::create(&store, capped).await.unwrap();
    for device in ["dev-a", "dev-a", "dev-b", "apikey:ci"] {
        TokenStore::issue(&store, cid, device).await.unwrap();
    }
    TokenStore::issue_with_ttl(
        &store,
        cid,
        "cast:Den",
        3600,
        pharos_core::TokenScope::Playback,
    )
    .await
    .unwrap();
    TokenStore::issue_with_ttl(&store, cid, "dev-gone", 0, pharos_core::TokenScope::Full)
        .await
        .unwrap();
    let sessions = |device: &'static str| {
        let store = &store;
        async move {
            TokenStore::count_sessions_excluding_device(store, cid, device)
                .await
                .unwrap()
        }
    };
    assert_eq!(sessions("dev-a").await, 1, "dev-b only");
    assert_eq!(sessions("dev-new").await, 2, "dev-a and dev-b");

    // 051 FR-801 (V1597): the device list is the same set, one entry per
    // device, with the app it signed in from and its latest use.
    let listed = TokenStore::sessions_for(&store, cid).await.unwrap();
    let ids: Vec<&str> = listed.iter().map(|d| d.device_id.as_str()).collect();
    assert_eq!(listed.len(), 2, "dev-a and dev-b only: {ids:?}");
    assert!(listed
        .iter()
        .all(|d| d.client.is_none() && d.last_used_unix_secs.is_none()));
    let used = TokenStore::issue(&store, cid, "dev-b").await.unwrap();
    TokenStore::set_token_client(&store, used.0.expose(), "Pharos TV")
        .await
        .unwrap();
    TokenStore::touch_token(&store, used.0.expose(), 4_000_000_000)
        .await
        .unwrap();
    // An older stamp never moves the time back.
    TokenStore::touch_token(&store, used.0.expose(), 3_000_000_000)
        .await
        .unwrap();
    // An unknown token is no error.
    TokenStore::touch_token(&store, "no-such-token", 1)
        .await
        .unwrap();
    let listed = TokenStore::sessions_for(&store, cid).await.unwrap();
    assert_eq!(listed[0].device_id, "dev-b", "most recently used first");
    assert_eq!(listed[0].client.as_deref(), Some("Pharos TV"));
    assert_eq!(listed[0].last_used_unix_secs, Some(4_000_000_000));
    assert_eq!(listed[1].device_id, "dev-a");
    // A child token (a session's media token) in use keeps its parent's
    // device fresh, and is never a device of its own.
    let parent = pharos_core::TokenId(TokenStore::token_id(&store, used.0.expose()));
    let child = TokenStore::issue_child_with_ttl(
        &store,
        cid,
        "media",
        3600,
        pharos_core::TokenScope::Media,
        &parent,
    )
    .await
    .unwrap();
    TokenStore::touch_token(&store, child.secret.0.expose(), 4_100_000_000)
        .await
        .unwrap();
    let listed = TokenStore::sessions_for(&store, cid).await.unwrap();
    assert_eq!(listed.len(), 2, "the child is not a device: {listed:?}");
    assert_eq!(listed[0].last_used_unix_secs, Some(4_100_000_000));

    // Login lookup: case-insensitive, every case variant returned, exact first.
    UserStore::create(&store, user_record("Mixed-Case"))
        .await
        .unwrap();
    UserStore::create(&store, user_record("mixed-case"))
        .await
        .unwrap();
    let names = |found: Vec<UserRecord>| found.into_iter().map(|u| u.name).collect::<Vec<_>>();
    assert_eq!(
        names(
            UserStore::lookup_by_name_ignore_case(&store, "MIXED-CASE")
                .await
                .unwrap()
        ),
        ["Mixed-Case", "mixed-case"]
    );
    assert_eq!(
        names(
            UserStore::lookup_by_name_ignore_case(&store, "mixed-case")
                .await
                .unwrap()
        ),
        ["mixed-case", "Mixed-Case"],
        "the exact match comes first"
    );
    assert_eq!(
        names(
            UserStore::lookup_by_name_ignore_case(&store, "CONFORMANCE-USER")
                .await
                .unwrap()
        ),
        ["conformance-user"]
    );
    assert!(UserStore::lookup_by_name_ignore_case(&store, "nobody-here")
        .await
        .unwrap()
        .is_empty());

    // -----------------------------------------------------------------
    // 3. TokenStore
    // -----------------------------------------------------------------
    let token = TokenStore::issue(&store, uid, "conformance-device")
        .await
        .unwrap();
    let resolved = TokenStore::resolve(&store, token.0.expose()).await.unwrap();
    assert_eq!(resolved, uid);

    let tokens = TokenStore::tokens_for(&store, uid).await.unwrap();
    assert!(tokens.iter().any(|t| t.device_id == "conformance-device"));

    let revoked = TokenStore::revoke_tokens_by_device(&store, uid, "conformance-device")
        .await
        .unwrap();
    assert_eq!(
        revoked.rows, 1,
        "revoke_tokens_by_device must report 1 row dropped"
    );
    assert_eq!(
        revoked
            .sessions
            .iter()
            .map(|d| d.device_id.as_str())
            .collect::<Vec<_>>(),
        ["conformance-device"],
        "the revoke names the session it removed"
    );
    assert!(
        TokenStore::resolve(&store, token.0.expose()).await.is_err(),
        "resolving a device-revoked token must fail"
    );

    // Issue + revoke-by-value a fresh token.
    let token2 = TokenStore::issue(&store, uid, "device-2").await.unwrap();
    TokenStore::resolve(&store, token2.0.expose())
        .await
        .unwrap();
    // A token id stands in for the token and dies with it, and is not the
    // token itself.
    let token2_id = TokenStore::token_id(&store, token2.0.expose());
    assert_ne!(token2_id, token2.0.expose());
    assert_eq!(
        TokenStore::resolve_token_id(&store, &token2_id)
            .await
            .unwrap(),
        uid
    );
    TokenStore::revoke(&store, token2.0.expose()).await.unwrap();
    assert!(
        TokenStore::resolve_token_id(&store, &token2_id)
            .await
            .is_err(),
        "a revoked token's id must not resolve"
    );
    assert!(
        TokenStore::resolve(&store, token2.0.expose())
            .await
            .is_err(),
        "resolving a value-revoked token must fail"
    );

    // revoke_sessions_except spares only `keep`, and only for that user.
    let keep = TokenStore::issue(&store, uid, "keep-device").await.unwrap();
    let other = TokenStore::issue(&store, uid, "other-device")
        .await
        .unwrap();
    let api_key = TokenStore::issue(&store, uid, "apikey:conformance")
        .await
        .unwrap();
    // Only the exact prefix marks a key: the backends must agree that a
    // differently cased lookalike is an ordinary session.
    let lookalike = TokenStore::issue(&store, uid, "APIKEY:conformance")
        .await
        .unwrap();
    let stranger_rec = user_record("conformance-stranger");
    let stranger_id = stranger_rec.id;
    UserStore::create(&store, stranger_rec).await.unwrap();
    let stranger = TokenStore::issue(&store, stranger_id, "stranger-device")
        .await
        .unwrap();
    let dropped = TokenStore::revoke_sessions_except(
        &store,
        uid,
        Some(pharos_core::Keep::Token(keep.0.expose())),
    )
    .await
    .unwrap();
    assert_eq!(
        dropped.rows, 2,
        "revoke_sessions_except must drop only the others"
    );
    let mut named: Vec<_> = dropped
        .sessions
        .iter()
        .map(|d| d.device_id.as_str())
        .collect();
    named.sort_unstable();
    assert_eq!(
        named,
        ["APIKEY:conformance", "other-device"],
        "the sessions removed, not the key or the kept one"
    );
    assert!(TokenStore::resolve(&store, lookalike.0.expose())
        .await
        .is_err());
    TokenStore::resolve(&store, keep.0.expose()).await.unwrap();
    assert!(TokenStore::resolve(&store, other.0.expose()).await.is_err());
    TokenStore::resolve(&store, stranger.0.expose())
        .await
        .expect("another user's token must survive");
    let dropped = TokenStore::revoke_sessions_except(&store, uid, None)
        .await
        .unwrap();
    assert_eq!(dropped.rows, 1, "None keeps nothing");
    assert!(TokenStore::resolve(&store, keep.0.expose()).await.is_err());
    TokenStore::resolve(&store, api_key.0.expose())
        .await
        .expect("an API key is not a session and must survive");

    // B543 / V438 — a child token goes with its parent, whichever way the
    // parent goes; an unrelated token and a stranger's token stay.
    {
        use pharos_core::{TokenId, TokenScope, TokenSelector};
        let child_of = |parent: TokenId| {
            let store = &store;
            async move {
                TokenStore::issue_child_with_ttl(
                    store,
                    uid,
                    "child-device",
                    3600,
                    TokenScope::Media,
                    &parent,
                )
                .await
                .unwrap()
            }
        };
        let live = |secret: &pharos_core::AuthToken| {
            let store = &store;
            let secret = secret.0.expose().to_owned();
            async move { TokenStore::resolve(store, &secret).await.is_ok() }
        };

        // By secret.
        let parent = TokenStore::issue_with_ttl(&store, uid, "p-secret", 3600, TokenScope::Full)
            .await
            .unwrap();
        let child = child_of(parent.id.clone()).await;
        assert_eq!(
            TokenStore::count_live_children(
                &store,
                uid,
                TokenSelector::Token(parent.secret.0.expose())
            )
            .await
            .unwrap(),
            1
        );
        TokenStore::revoke(&store, parent.secret.0.expose())
            .await
            .unwrap();
        assert!(!live(&child.secret).await, "revoke takes the child");

        // By id.
        let parent = TokenStore::issue_with_ttl(&store, uid, "p-id", 3600, TokenScope::Full)
            .await
            .unwrap();
        let child = child_of(parent.id.clone()).await;
        TokenStore::revoke_by_id(&store, &parent.id).await.unwrap();
        assert!(!live(&child.secret).await, "revoke_by_id takes the child");

        // By device; the child's own device id does not match.
        let parent = TokenStore::issue_with_ttl(&store, uid, "p-device", 3600, TokenScope::Full)
            .await
            .unwrap();
        let child = child_of(parent.id.clone()).await;
        assert_eq!(
            TokenStore::count_live_children(&store, uid, TokenSelector::Device("p-device"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            TokenStore::revoke_tokens_by_device(&store, uid, "p-device")
                .await
                .unwrap()
                .rows,
            1
        );
        assert!(
            !live(&child.secret).await,
            "revoke_tokens_by_device takes the child"
        );

        // A session whose device id is a child's reserved one (an older
        // client's) takes only its own family, never another session's
        // children (CR on batch #1618). Disarm check: without the
        // parentless clause the delete takes the other session's child.
        let owner = TokenStore::issue_with_ttl(&store, uid, "p-owner", 3600, TokenScope::Full)
            .await
            .unwrap();
        let theirs = child_of(owner.id.clone()).await;
        let lookalike =
            TokenStore::issue_with_ttl(&store, uid, "child-device", 3600, TokenScope::Full)
                .await
                .unwrap();
        let gone = TokenStore::revoke_tokens_by_device(&store, uid, "child-device")
            .await
            .unwrap();
        assert_eq!(gone.rows, 1);
        assert!(!live(&lookalike.secret).await);
        assert!(live(&theirs.secret).await, "another session's child stays");
        TokenStore::revoke(&store, owner.secret.0.expose())
            .await
            .unwrap();

        // The device count takes the device's sessions' descendants only:
        // a child carrying the label is not a session, and its own child
        // is not counted (CR on batch #1618). Disarm check: joining on any
        // parent with the label counts 2.
        let host = TokenStore::issue_with_ttl(&store, uid, "p-host", 3600, TokenScope::Full)
            .await
            .unwrap();
        let labelled = TokenStore::issue_child_with_ttl(
            &store,
            uid,
            "p-label",
            3600,
            TokenScope::Full,
            &host.id,
        )
        .await
        .unwrap();
        let _grand = child_of(labelled.id.clone()).await;
        let session = TokenStore::issue_with_ttl(&store, uid, "p-label", 3600, TokenScope::Full)
            .await
            .unwrap();
        let _own = child_of(session.id.clone()).await;
        assert_eq!(
            TokenStore::count_live_children(&store, uid, TokenSelector::Device("p-label"))
                .await
                .unwrap(),
            1
        );
        TokenStore::revoke(&store, host.secret.0.expose())
            .await
            .unwrap();
        TokenStore::revoke(&store, session.secret.0.expose())
            .await
            .unwrap();

        // On a caller's behalf: only while the caller's session is live and
        // on another device, checked in the delete itself (CR on batch
        // #1618). A child token speaks for its session.
        let target = TokenStore::issue_with_ttl(&store, uid, "p-target", 3600, TokenScope::Full)
            .await
            .unwrap();
        let caller = TokenStore::issue_with_ttl(&store, uid, "p-caller", 3600, TokenScope::Full)
            .await
            .unwrap();
        let callers_child = child_of(caller.id.clone()).await;
        let on_own =
            TokenStore::revoke_device_for(&store, uid, "p-caller", callers_child.secret.0.expose())
                .await
                .unwrap();
        assert_eq!(on_own.rows, 0, "the caller's own device is refused");
        let gone = TokenStore::revoke_device_for(&store, uid, "p-target", "not-a-token")
            .await
            .unwrap();
        assert_eq!(
            gone.rows, 0,
            "a caller signed out meanwhile removes nothing"
        );
        assert!(live(&target.secret).await);
        let done =
            TokenStore::revoke_device_for(&store, uid, "p-target", callers_child.secret.0.expose())
                .await
                .unwrap();
        assert_eq!(done.rows, 1);
        assert!(!live(&target.secret).await);
        assert!(live(&caller.secret).await);
        TokenStore::revoke(&store, caller.secret.0.expose())
            .await
            .unwrap();

        // By session sweep; the kept token's own children are not counted.
        let parent = TokenStore::issue_with_ttl(&store, uid, "p-sweep", 3600, TokenScope::Full)
            .await
            .unwrap();
        let child = child_of(parent.id.clone()).await;
        let keep = TokenStore::issue_with_ttl(&store, uid, "p-keep", 3600, TokenScope::Full)
            .await
            .unwrap();
        let keep_id = keep.id.clone();
        let keep = keep.secret;
        assert_eq!(
            TokenStore::count_live_children(
                &store,
                uid,
                TokenSelector::AllExcept(Some(pharos_core::Keep::Session(keep.0.expose())))
            )
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            TokenStore::count_live_children(
                &store,
                uid,
                TokenSelector::AllExcept(Some(pharos_core::Keep::Session(
                    parent.secret.0.expose()
                )))
            )
            .await
            .unwrap(),
            0,
            "the kept parent's child is not counted"
        );
        let kept_child = child_of(keep_id.clone()).await;
        let swept = TokenStore::revoke_sessions_except(
            &store,
            uid,
            Some(pharos_core::Keep::Session(keep.0.expose())),
        )
        .await
        .unwrap();
        assert!(!live(&child.secret).await, "the sweep takes the child");
        assert!(live(&keep).await);
        // The kept session goes on streaming: its own child stays (CR on
        // #1604), and a child is never counted as a session removed.
        assert!(
            live(&kept_child.secret).await,
            "the kept session's child survives the sweep"
        );
        assert!(
            swept.sessions.iter().all(|d| d.device_id == "p-sweep"),
            "only parent sessions are named: {:?}",
            swept.sessions
        );

        // Kept by a child (a manage token resuming the native API): the
        // child resolves to its parent's session, so the parent, the child
        // and its siblings all stay, and the device is the parent's (CR on
        // batch #1618).
        let other =
            TokenStore::issue_with_ttl(&store, uid, "p-other-sweep", 3600, TokenScope::Full)
                .await
                .unwrap();
        let sibling = child_of(keep_id.clone()).await;
        assert_eq!(
            TokenStore::session_device_for_token(&store, kept_child.secret.0.expose())
                .await
                .unwrap()
                .as_deref(),
            Some("p-keep"),
            "a child answers its session's device, not its own id"
        );
        assert_eq!(
            TokenStore::device_for_token(&store, kept_child.secret.0.expose())
                .await
                .unwrap()
                .as_deref(),
            Some("child-device"),
            "device_for_token still answers the token's own"
        );
        TokenStore::revoke_sessions_except(
            &store,
            uid,
            Some(pharos_core::Keep::Session(kept_child.secret.0.expose())),
        )
        .await
        .unwrap();
        assert!(live(&keep).await, "the child's parent stays");
        assert!(live(&kept_child.secret).await, "the keeping child stays");
        assert!(live(&sibling.secret).await, "its sibling stays");
        assert!(!live(&other.secret).await, "another session goes");

        // Nested: a manage token minted from another (session -> child ->
        // grandchild). The grandchild keeps the whole family, answers the
        // session's device, and its use reaches the session (CR on batch
        // #1618).
        let grandchild = child_of(kept_child.id.clone()).await;
        let stranger =
            TokenStore::issue_with_ttl(&store, uid, "p-nested-other", 3600, TokenScope::Full)
                .await
                .unwrap();
        assert_eq!(
            TokenStore::session_device_for_token(&store, grandchild.secret.0.expose())
                .await
                .unwrap()
                .as_deref(),
            Some("p-keep")
        );
        TokenStore::touch_token(&store, grandchild.secret.0.expose(), 2_000_000_000)
            .await
            .unwrap();
        let used = TokenStore::sessions_for(&store, uid)
            .await
            .unwrap()
            .into_iter()
            .find(|d| d.device_id == "p-keep")
            .and_then(|d| d.last_used_unix_secs);
        assert_eq!(
            used,
            Some(2_000_000_000),
            "the grandchild's use reaches the session"
        );
        TokenStore::revoke_sessions_except(
            &store,
            uid,
            Some(pharos_core::Keep::Session(grandchild.secret.0.expose())),
        )
        .await
        .unwrap();
        for (t, what) in [
            (&keep, "the session"),
            (&kept_child.secret, "the middle child"),
            (&grandchild.secret, "the keeping grandchild"),
            (&sibling.secret, "a sibling"),
        ] {
            assert!(live(t).await, "{what} stays");
        }
        assert!(!live(&stranger.secret).await, "another session goes");

        // A password change keeps the request's own token and the parents
        // it hangs from, nothing more: the session's other children go
        // (CR on batch #1618). Disarm check: keeping the whole family, the
        // count reads 0 and the sibling stays.
        assert_eq!(
            TokenStore::count_live_children(
                &store,
                uid,
                TokenSelector::AllExcept(Some(pharos_core::Keep::Token(
                    grandchild.secret.0.expose()
                )))
            )
            .await
            .unwrap(),
            1,
            "the sibling is counted"
        );
        TokenStore::revoke_sessions_except(
            &store,
            uid,
            Some(pharos_core::Keep::Token(grandchild.secret.0.expose())),
        )
        .await
        .unwrap();
        for (t, what) in [
            (&keep, "the session"),
            (&kept_child.secret, "the middle child"),
            (&grandchild.secret, "the request's token"),
        ] {
            assert!(live(t).await, "{what} stays");
        }
        assert!(
            !live(&sibling.secret).await,
            "the session's other child goes"
        );

        // The count leaves out the kept session's whole family, the
        // grandchild too, and the kept device is not named as signed out
        // when an older token of it goes (CR on batch #1618). Disarm check:
        // with the parent-only exclusion the count reads 2.
        let leaving = TokenStore::issue_with_ttl(&store, uid, "p-leaving", 3600, TokenScope::Full)
            .await
            .unwrap();
        let leaving_child = child_of(leaving.id.clone()).await;
        let older_here = TokenStore::issue_with_ttl(&store, uid, "p-keep", 3600, TokenScope::Full)
            .await
            .unwrap();
        assert_eq!(
            TokenStore::count_live_children(
                &store,
                uid,
                TokenSelector::AllExcept(Some(pharos_core::Keep::Session(
                    grandchild.secret.0.expose()
                )))
            )
            .await
            .unwrap(),
            1,
            "only the leaving session's child is counted"
        );
        // A kept session that is gone, asked to revoke nothing then, does.
        let gone = "a-token-not-on-file";
        assert_eq!(
            TokenStore::count_live_children(
                &store,
                uid,
                TokenSelector::AllExcept(Some(pharos_core::Keep::Session(gone)))
            )
            .await
            .unwrap(),
            0
        );
        let none =
            TokenStore::revoke_sessions_except(&store, uid, Some(pharos_core::Keep::Session(gone)))
                .await
                .unwrap();
        assert_eq!(none.rows, 0, "a gone kept session revokes nothing");
        // An expired kept session is gone too (CR on batch #1618). Disarm
        // check: without the expiry in the chain, it revokes the rest.
        let expired_keep =
            TokenStore::issue_with_ttl(&store, uid, "p-expired-keep", -10, TokenScope::Full)
                .await
                .unwrap();
        let none = TokenStore::revoke_sessions_except(
            &store,
            uid,
            Some(pharos_core::Keep::Session(expired_keep.secret.0.expose())),
        )
        .await
        .unwrap();
        assert_eq!(none.rows, 0, "an expired kept session revokes nothing");
        TokenStore::revoke(&store, expired_keep.secret.0.expose())
            .await
            .unwrap();
        assert!(live(&leaving.secret).await && live(&keep).await);
        let swept = TokenStore::revoke_sessions_except(
            &store,
            uid,
            Some(pharos_core::Keep::Session(grandchild.secret.0.expose())),
        )
        .await
        .unwrap();
        assert!(!live(&older_here.secret).await, "the older token goes");
        assert!(!live(&leaving_child.secret).await);
        assert!(live(&grandchild.secret).await && live(&keep).await);
        let named: Vec<&str> = swept
            .sessions
            .iter()
            .map(|d| d.device_id.as_str())
            .collect();
        assert_eq!(named, ["p-leaving"], "the kept device is not named");

        // An expired child is not counted; a missing parent is refused; a
        // child of one parent survives another parent's revoke.
        let parent = TokenStore::issue_with_ttl(&store, uid, "p-exp", 3600, TokenScope::Full)
            .await
            .unwrap();
        let other = TokenStore::issue_with_ttl(&store, uid, "p-other", 3600, TokenScope::Full)
            .await
            .unwrap();
        let expired = TokenStore::issue_child_with_ttl(
            &store,
            uid,
            "child-device",
            -10,
            TokenScope::Media,
            &parent.id,
        )
        .await
        .unwrap();
        let live_child = child_of(other.id.clone()).await;
        assert_eq!(
            TokenStore::count_live_children(
                &store,
                uid,
                TokenSelector::Token(parent.secret.0.expose())
            )
            .await
            .unwrap(),
            0
        );
        TokenStore::revoke(&store, parent.secret.0.expose())
            .await
            .unwrap();
        assert!(!live(&expired.secret).await);
        assert!(
            live(&live_child.secret).await,
            "another parent's child stays"
        );
        assert!(
            TokenStore::issue_child_with_ttl(
                &store,
                uid,
                "child-device",
                60,
                TokenScope::Media,
                &TokenId("nope".into()),
            )
            .await
            .is_err(),
            "a child needs a stored parent"
        );

        // A child never outlives its parent, and an expired or missing
        // parent issues nothing.
        let short = TokenStore::issue_with_ttl(&store, uid, "p-short", 10, TokenScope::Full)
            .await
            .unwrap();
        let clamped = TokenStore::issue_child_with_ttl(
            &store,
            uid,
            "child-device",
            3600,
            TokenScope::Media,
            &short.id,
        )
        .await
        .unwrap();
        assert!(
            clamped.expires_at <= short.expires_at,
            "child {} outlives parent {}",
            clamped.expires_at,
            short.expires_at
        );
        let roomy = TokenStore::issue_child_with_ttl(
            &store,
            uid,
            "child-device",
            5,
            TokenScope::Media,
            &short.id,
        )
        .await
        .unwrap();
        assert!(roomy.expires_at < short.expires_at, "a shorter ttl is kept");
        let gone = TokenStore::issue_with_ttl(&store, uid, "p-gone", -10, TokenScope::Full)
            .await
            .unwrap();
        assert!(matches!(
            TokenStore::issue_child_with_ttl(
                &store,
                uid,
                "child-device",
                60,
                TokenScope::Media,
                &gone.id,
            )
            .await,
            Err(pharos_core::AuthError::InvalidToken)
        ));
        assert!(matches!(
            TokenStore::issue_child_with_ttl(
                &store,
                uid,
                "child-device",
                60,
                TokenScope::Media,
                &TokenId("nope".into()),
            )
            .await,
            Err(pharos_core::AuthError::InvalidToken)
        ));

        // Deleting the user takes parent and child.
        let doomed = user_record("doomed");
        let did = doomed.id;
        UserStore::create(&store, doomed).await.unwrap();
        let p = TokenStore::issue_with_ttl(&store, did, "d", 3600, TokenScope::Full)
            .await
            .unwrap();
        let c = TokenStore::issue_child_with_ttl(
            &store,
            did,
            "child-device",
            60,
            TokenScope::Media,
            &p.id,
        )
        .await
        .unwrap();
        UserStore::delete(&store, did).await.unwrap();
        assert!(!live(&c.secret).await, "user delete takes the child");
        assert!(!live(&p.secret).await);
    }

    // -----------------------------------------------------------------
    // 4. MediaStore
    // -----------------------------------------------------------------
    let item_id: MediaId = 1;
    let mut item = media_item(item_id, "The Conformance Movie");
    item.metadata.overview = Some("A movie about proving parity.".into());
    MediaStore::put(&store, item.clone()).await.unwrap();

    let got_item = MediaStore::get(&store, item_id).await.unwrap();
    // created_at is server-stamped on first insert but we supplied it
    // explicitly, so the round-trip must be exact.
    assert_eq!(got_item, item);

    let listed_items = MediaStore::list(&store).await.unwrap();
    assert!(listed_items.iter().any(|i| i.id == item_id));

    // B811 / V761 — a batch fetch skips ids with no row and returns the same
    // row `get` does, on both backends (order is covered in it_sqlite).
    let batch = MediaStore::get_many(&store, &[990_999, item_id, 990_998])
        .await
        .unwrap();
    assert_eq!(batch, vec![item.clone()]);
    assert!(MediaStore::get_many(&store, &[]).await.unwrap().is_empty());

    // B831 / V781 — newest-first with the id tiebreak and a limit is answered
    // by the store, and agrees with sorting the full list in memory.
    let mut every = MediaStore::list(&store).await.unwrap();
    every.sort_by(|a, b| {
        b.created_at
            .unwrap_or(i64::MIN)
            .cmp(&a.created_at.unwrap_or(i64::MIN))
            .then(b.id.cmp(&a.id))
    });
    let newest = MediaStore::query(
        &store,
        &MediaQuery {
            limit: Some(3),
            sort: vec![
                (
                    pharos_core::SortKey::DateCreated,
                    pharos_core::SortDir::Desc,
                ),
                (pharos_core::SortKey::Id, pharos_core::SortDir::Desc),
            ],
            ..MediaQuery::default()
        },
    )
    .await
    .unwrap()
    .0;
    assert_eq!(
        newest.iter().map(|i| i.id).collect::<Vec<_>>(),
        every.iter().take(3).map(|i| i.id).collect::<Vec<_>>()
    );

    // B257 — the row holding a path is found by the path, whatever its id.
    assert_eq!(
        MediaStore::id_at_path(&store, &item.path).await.unwrap(),
        Some(item_id)
    );
    assert_eq!(
        MediaStore::id_at_path(
            &store,
            std::path::Path::new("/media/conformance/absent.mkv")
        )
        .await
        .unwrap(),
        None
    );

    let q = MediaQuery::default();
    let (page, total) = MediaStore::query(&store, &q).await.unwrap();
    assert!(total >= 1);
    assert!(page.iter().any(|i| i.id == item_id));

    // 004-books (T070) — reading order, asserted on BOTH backends because that
    // is the whole reason the column expression is what it is. SQLite sorts
    // NULLs FIRST in ASC and Postgres sorts them LAST, so a bare
    // `book_series_index` would put the unnumbered volume ahead of book one on
    // one engine and behind it on the other: the same query, two orders,
    // neither of them wrong-looking. The store coalesces NULL to a sentinel so
    // "unknown is not first" holds everywhere (migration 0053).
    for (id, title, index) in [
        (9001 as MediaId, "Second", Some(2u32)),
        (9002, "Unnumbered", None),
        (9003, "First", Some(1)),
    ] {
        let mut book = media_item(id, title);
        book.kind = MediaKind::Book;
        book.path = format!("/media/conformance/books/{title}.epub").into();
        book.book = Some(pharos_core::BookMeta {
            format: pharos_core::BookFormat::Epub,
            series_name: Some("Conformance Chronicles".into()),
            series_index: index,
            ..Default::default()
        });
        MediaStore::put(&store, book).await.unwrap();
    }
    let reading_order = MediaQuery {
        kinds: vec![MediaKind::Book],
        sort: vec![
            (pharos_core::SortKey::BookSeries, pharos_core::SortDir::Asc),
            (
                pharos_core::SortKey::BookSeriesIndex,
                pharos_core::SortDir::Asc,
            ),
            (pharos_core::SortKey::Name, pharos_core::SortDir::Asc),
        ],
        ..Default::default()
    };
    let (books, _) = MediaStore::query(&store, &reading_order).await.unwrap();
    // Filtered to THIS series: the postgres backend runs against a shared
    // database that other tests have already written books into, so asserting
    // the whole list would fail on leftovers rather than on ordering.
    let titles: Vec<&str> = books
        .iter()
        .filter(|i| {
            i.book.as_ref().and_then(|b| b.series_name.as_deref()) == Some("Conformance Chronicles")
        })
        .map(|i| i.title.as_str())
        .collect();
    assert_eq!(
        titles,
        ["First", "Second", "Unnumbered"],
        "an unnumbered volume sorts LAST within its series on every backend"
    );

    let search_q = pharos_core::SearchQuery {
        term: "Conformance".into(),
        kinds: Vec::new(),
        limit: 10,
        offset: 0,
    };
    let (hits, hit_total) = MediaStore::search(&store, &search_q).await.unwrap();
    assert!(hit_total >= 1);
    assert!(hits.iter().any(|i| i.id == item_id));

    // begin_scan -> mark_seen -> sweep_unseen basic cycle.
    let root = std::path::Path::new("/media/conformance");
    let scan_id = MediaStore::begin_scan(&store, root).await.unwrap();
    MediaStore::mark_seen(&store, item_id, scan_id, 1_700_000_000, 1024)
        .await
        .unwrap();
    let state = MediaStore::scan_state(&store, item_id).await.unwrap();
    assert!(state.is_some(), "mark_seen must persist a scan_state row");

    // Sweep this scan run under the root: item_id was marked seen by
    // scan_id, so it must survive; a second item that is never marked
    // must be swept.
    let stray_id: MediaId = 2;
    MediaStore::put(&store, media_item(stray_id, "Stray Unseen Item"))
        .await
        .unwrap();
    // ADR-0062: a swept item's translation rows go with it; a kept item's stay.
    let stray_owner = TranslationOwner::Item(stray_id);
    let kept_owner = TranslationOwner::Item(item_id);
    let row = LocalizedText {
        language: "eng".into(),
        overview: Some("text".into()),
        ..Default::default()
    };
    for owner in [&stray_owner, &kept_owner] {
        MetadataTranslationStore::upsert_translations(&store, owner, std::slice::from_ref(&row), 1)
            .await
            .unwrap();
    }
    let swept = MediaStore::sweep_unseen(&store, scan_id, "/media/conformance")
        .await
        .unwrap();
    let left = MetadataTranslationStore::translations_for(
        &store,
        &[stray_owner, kept_owner.clone()],
        &["eng".to_string()],
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        left.iter().map(|(o, _)| o.clone()).collect::<Vec<_>>(),
        vec![kept_owner],
        "a swept item's translation rows are cleared"
    );
    assert!(
        swept.contains(&stray_id),
        "sweep_unseen must remove the unmarked item"
    );
    assert!(
        !swept.contains(&item_id),
        "sweep_unseen must not remove the marked item"
    );
    MediaStore::finish_scan(&store, scan_id, 1, 1)
        .await
        .unwrap();

    // T117 — the BATCHED mark, which is the path a real scan actually takes.
    //
    // `mark_seen_batch` had a sqlite override and no postgres one, so on the
    // deployment every scan fell back to the trait default: one autocommit
    // UPDATE per file, 13k transactions and 13k WAL flushes for a 13k-file
    // library, on the same device the segment cache reads from. Nothing in the
    // suite called it, so a broken batch query would have compiled, passed
    // `just test`, and only failed in production.
    let batch_root = std::path::Path::new("/media/conformance-batch");
    let batch_scan = MediaStore::begin_scan(&store, batch_root).await.unwrap();
    let a: MediaId = 900;
    let b: MediaId = 901;
    let never_marked: MediaId = 902;
    for (id, title) in [
        (a, "Batched A"),
        (b, "Batched B"),
        (never_marked, "Batched C"),
    ] {
        let mut it = media_item(id, title);
        it.path = format!("/media/conformance-batch/{id}.mkv").into();
        MediaStore::put(&store, it).await.unwrap();
    }
    MediaStore::mark_seen_batch(
        &store,
        &[(a, 1_700_000_100, 4096), (b, 1_700_000_200, 8192)],
        batch_scan,
    )
    .await
    .unwrap();

    // Every row in the batch must carry ITS OWN mtime/size, not the last one's
    // — a positional UNNEST that mismatched its arrays would still "work" here
    // if the values were not checked per row.
    let sa = MediaStore::scan_state(&store, a).await.unwrap().unwrap();
    let sb = MediaStore::scan_state(&store, b).await.unwrap().unwrap();
    assert_eq!(sa.file_mtime, 1_700_000_100, "row A keeps its own mtime");
    assert_eq!(sa.file_size, 4096, "row A keeps its own size");
    assert_eq!(sb.file_mtime, 1_700_000_200, "row B keeps its own mtime");
    assert_eq!(sb.file_size, 8192, "row B keeps its own size");

    // …and the batch must satisfy the sweep exactly as per-row marks do (V10):
    // a batched mark that did not commit reads as UNSEEN and the row is deleted.
    let swept = MediaStore::sweep_unseen(&store, batch_scan, "/media/conformance-batch")
        .await
        .unwrap();
    assert!(
        swept.contains(&never_marked),
        "an item absent from the batch must still be swept"
    );
    assert!(
        !swept.contains(&a) && !swept.contains(&b),
        "a batched mark must protect its rows from the sweep: swept {swept:?}"
    );
    MediaStore::finish_scan(&store, batch_scan, 2, 1)
        .await
        .unwrap();

    // An empty batch is a no-op, not an error: a scan whose final flush has
    // nothing left must not fail.
    MediaStore::mark_seen_batch(&store, &[], batch_scan)
        .await
        .expect("an empty batch is a no-op");

    // audio_items_needing_art — the album-art pass's eligibility query. Exercised
    // here rather than only in a unit test because sqlx checks neither
    // placeholder arity nor column names at compile time, so a `?` vs `$1` slip
    // or a boolean-literal difference between the engines only surfaces against
    // a real database.
    let track_id: MediaId = 3;
    let mut track = media_item(track_id, "A Coverless Track");
    track.kind = MediaKind::Audio;
    track.probe.album = Some("Conformance Album".into());
    track.probe.album_artist = Some("The Conformance Band".into());
    MediaStore::put(&store, track.clone()).await.unwrap();

    // The `match_external_id` a miss reached by the current lookup carries.
    const MISS_MARKER: &str = "miss-v2";
    let needing = MediaStore::audio_items_needing_art(&store, 10, 1_800_000_000, MISS_MARKER)
        .await
        .unwrap();
    assert!(
        needing.iter().any(|i| i.id == track_id),
        "a coverless audio track must be eligible for an album-art lookup"
    );
    assert!(
        needing.iter().all(|i| i.kind == MediaKind::Audio),
        "the query must not return movies or episodes"
    );

    // A cached cover flips has_primary_art, which must drop the track out —
    // otherwise every track of a resolved album re-runs a rate-limited search.
    MediaStore::set_artwork(
        &store,
        track_id,
        "Primary",
        "musicbrainz",
        "/cache/primary/audio/3.jpg",
    )
    .await
    .unwrap();
    assert!(
        MediaStore::get(&store, track_id)
            .await
            .unwrap()
            .has_primary_art,
        "a downloaded musicbrainz Primary is item-servable"
    );
    let after_art = MediaStore::audio_items_needing_art(&store, 10, 1_800_000_000, MISS_MARKER)
        .await
        .unwrap();
    assert!(
        !after_art.iter().any(|i| i.id == track_id),
        "a track that now has art must leave the eligible set"
    );

    // clear_provider_artwork — the escape hatch for a matcher whose PICKS were
    // wrong rather than whose data changed. Exercised here because it is two
    // statements against real tables and its ordering matters: the items must
    // be reset while the artwork rows still say which items they were.
    assert!(
        MediaStore::get(&store, track_id)
            .await
            .unwrap()
            .has_primary_art,
        "precondition: the track has provider art"
    );
    let cleared = MediaStore::clear_provider_artwork(&store, "musicbrainz")
        .await
        .unwrap();
    assert!(cleared >= 1, "the covered track must be reset");
    let after_clear = MediaStore::get(&store, track_id).await.unwrap();
    assert!(
        !after_clear.has_primary_art,
        "clearing provider art must drop the denormalised flag"
    );
    assert_eq!(after_clear.match_source, None, "and re-open the match");
    assert!(
        MediaStore::audio_items_needing_art(&store, 10, 1_800_000_000, MISS_MARKER)
            .await
            .unwrap()
            .iter()
            .any(|i| i.id == track_id),
        "a cleared track must be eligible again"
    );
    // Art from another provider is untouched — this clears one provider's
    // picks, not the artwork table.
    MediaStore::set_artwork(&store, track_id, "Backdrop", "tmdb", "/cache/b.jpg")
        .await
        .unwrap();
    MediaStore::clear_provider_artwork(&store, "musicbrainz")
        .await
        .unwrap();
    assert!(
        MediaStore::artwork_for(&store, track_id)
            .await
            .unwrap()
            .iter()
            .any(|(_, source, _)| source == "tmdb"),
        "another provider's artwork must survive"
    );

    // A stamped match state also removes it, so an unmatched album is not
    // re-searched on every pass.
    let unmatched_id: MediaId = 4;
    let mut unmatched = media_item(unmatched_id, "An Unmatchable Track");
    unmatched.kind = MediaKind::Audio;
    MediaStore::put(&store, unmatched).await.unwrap();
    MediaStore::set_item_match(
        &store,
        unmatched_id,
        "musicbrainz",
        MISS_MARKER,
        "none",
        None,
        1_900_000_000,
    )
    .await
    .unwrap();
    let after_stamp = MediaStore::audio_items_needing_art(&store, 10, 1_800_000_000, MISS_MARKER)
        .await
        .unwrap();
    assert!(
        !after_stamp.iter().any(|i| i.id == unmatched_id),
        "a freshly stamped track waits for the TTL, not the next pass"
    );

    // ...unless the verdict came from an OLDER query version. Otherwise an
    // improvement to the lookup does nothing for a month on exactly the albums
    // it fixes.
    // An unversioned stamp (what the very first release wrote) counts as
    // stale too — those are precisely the rows a bump needs to reach.
    MediaStore::set_item_match(
        &store,
        unmatched_id,
        "musicbrainz",
        "",
        "none",
        None,
        1_900_000_000,
    )
    .await
    .unwrap();
    assert!(
        MediaStore::audio_items_needing_art(&store, 10, 1_800_000_000, MISS_MARKER)
            .await
            .unwrap()
            .iter()
            .any(|i| i.id == unmatched_id),
        "an unversioned miss must be re-admitted"
    );
    MediaStore::set_item_match(
        &store,
        unmatched_id,
        "musicbrainz",
        "miss-v1",
        "none",
        None,
        1_900_000_000,
    )
    .await
    .unwrap();
    let after_bump = MediaStore::audio_items_needing_art(&store, 10, 1_800_000_000, MISS_MARKER)
        .await
        .unwrap();
    assert!(
        after_bump.iter().any(|i| i.id == unmatched_id),
        "a miss stamped by an older query version must be re-admitted at once"
    );

    // -----------------------------------------------------------------
    // 5. UserDataStore
    // -----------------------------------------------------------------
    let data = UserItemData {
        played: true,
        play_count: 3,
        last_played_position_ticks: 12_345,
        is_favorite: true,
        last_played_at: 1_700_000_500,
        ..Default::default()
    };
    UserDataStore::set_user_data(&store, uid, item_id, data)
        .await
        .unwrap();
    let got_data = UserDataStore::get_user_data(&store, uid, item_id)
        .await
        .unwrap();
    assert_eq!(got_data, data);

    // A playback report moves position and timestamp only; played, count,
    // favourite and the stored tracks are the report's to leave alone.
    let after_progress = UserDataStore::record_playback_progress(
        &store,
        uid,
        item_id,
        pharos_core::PlaybackProgress {
            position_ticks: 99_000,
            at: 1_700_000_900,
            audio_stream_index: Some(4),
            subtitle_stream_index: None,
            only_if_newer: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        after_progress,
        UserItemData {
            last_played_position_ticks: 99_000,
            last_played_at: 1_700_000_900,
            audio_stream_index: Some(4),
            ..data
        }
    );
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, item_id)
            .await
            .unwrap(),
        after_progress
    );
    // A held report older than the stored row changes nothing.
    let stale = UserDataStore::record_playback_progress(
        &store,
        uid,
        item_id,
        pharos_core::PlaybackProgress {
            position_ticks: 1,
            at: 1_700_000_100,
            audio_stream_index: Some(9),
            subtitle_stream_index: None,
            only_if_newer: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(stale, after_progress);
    // The same second is not newer either.
    let same_second = UserDataStore::record_playback_progress(
        &store,
        uid,
        item_id,
        pharos_core::PlaybackProgress {
            position_ticks: 2,
            at: 1_700_000_900,
            audio_stream_index: None,
            subtitle_stream_index: None,
            only_if_newer: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(same_second, after_progress);
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, item_id)
            .await
            .unwrap(),
        after_progress
    );

    // An offline play (ADR-0167) is written only when strictly newer than
    // the stored play, in the write itself (V1569); a finished one marks
    // played and counts one more; favourite and tracks stay as stored.
    let offline_id: MediaId = 9_002;
    MediaStore::put(&store, media_item(offline_id, "Offline Item"))
        .await
        .unwrap();
    let offline = |position_ticks, finished, at| pharos_core::OfflinePlay {
        position_ticks,
        finished,
        at,
        at_moved: false,
        record_id: 0,
    };
    use pharos_core::OfflineWrite::{NotNewer, Repeat, Stored};
    let first = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        offline(5_000, false, 1_700_000_200),
    )
    .await
    .unwrap();
    let first_row = UserItemData {
        last_played_position_ticks: 5_000,
        last_played_at: 1_700_000_200,
        ..Default::default()
    };
    assert_eq!(first, Stored(first_row), "no row yet: the play is the row");
    let held = UserItemData {
        play_count: 2,
        last_played_position_ticks: 8_000,
        is_favorite: true,
        last_played_at: 1_700_000_600,
        audio_stream_index: Some(3),
        ..Default::default()
    };
    UserDataStore::set_user_data(&store, uid, offline_id, held)
        .await
        .unwrap();
    for at in [1_700_000_500, 1_700_000_600] {
        let older =
            UserDataStore::record_offline_play(&store, uid, offline_id, offline(1, true, at))
                .await
                .unwrap();
        assert_eq!(
            older, NotNewer,
            "a play at {at} is not newer than the stored one"
        );
    }
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, offline_id)
            .await
            .unwrap(),
        held
    );
    let kept = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        offline(9_000, false, 1_700_000_700),
    )
    .await
    .unwrap();
    let kept_row = UserItemData {
        last_played_position_ticks: 9_000,
        last_played_at: 1_700_000_700,
        ..held
    };
    assert_eq!(kept, Stored(kept_row));
    let done = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        offline(9_500, true, 1_700_000_800),
    )
    .await
    .unwrap();
    let done_row = UserItemData {
        played: true,
        play_count: 3,
        last_played_position_ticks: 0,
        last_played_at: 1_700_000_800,
        ..held
    };
    assert_eq!(done, Stored(done_row));
    // CR review 15: a finished record put at the server's now, retried on
    // another replica after the first write, is not written over the
    // finished row it left: the play counts once, and the guard is in the
    // write itself. A record that is not finished, or dated by the device,
    // still goes through.
    let retried = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        pharos_core::OfflinePlay {
            at_moved: true,
            ..offline(0, true, 1_700_000_805)
        },
    )
    .await
    .unwrap();
    assert_eq!(retried, NotNewer, "a moved retry counted a second play");
    let watched_again = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        offline(0, true, 1_700_000_806),
    )
    .await
    .unwrap();
    let watched_again_row = UserItemData {
        play_count: 4,
        last_played_at: 1_700_000_806,
        ..done_row
    };
    assert_eq!(watched_again, Stored(watched_again_row));
    UserDataStore::set_user_data(&store, uid, offline_id, done_row)
        .await
        .unwrap();
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, offline_id)
            .await
            .unwrap(),
        done_row
    );

    // A record with an id (schema 62) is told from its retry by the id the
    // row keeps, whatever time the retry carries: a finished one put at now
    // over a finished row is a new play, and its retry, on any replica and at
    // any later time, is refused as a repeat. Each id is the row's until
    // another record writes it; the full 64 bits round-trip.
    let with_id = |position_ticks, finished, at, record_id| pharos_core::OfflinePlay {
        at_moved: true,
        record_id,
        ..offline(position_ticks, finished, at)
    };
    let again = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        with_id(0, true, 1_700_000_900, 77),
    )
    .await
    .unwrap();
    let again_row = UserItemData {
        play_count: 4,
        last_played_at: 1_700_000_900,
        ..done_row
    };
    assert_eq!(again, Stored(again_row), "a second watch with an id counts");
    for at in [1_700_000_900, 1_700_000_905] {
        let retry =
            UserDataStore::record_offline_play(&store, uid, offline_id, with_id(0, true, at, 77))
                .await
                .unwrap();
        assert_eq!(retry, Repeat, "the retry at {at} counted a second play");
    }
    for record_id in [78, u64::MAX] {
        let next = UserDataStore::record_offline_play(
            &store,
            uid,
            offline_id,
            with_id(
                4_000,
                false,
                1_700_000_910 + i64::from(record_id == u64::MAX),
                record_id,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(next, Stored(_)), "record {record_id}: {next:?}");
    }
    let retry = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        with_id(4_000, false, 1_700_000_990, u64::MAX),
    )
    .await
    .unwrap();
    assert_eq!(retry, Repeat, "the full 64 bits are kept");
    // CR #1638: the item keeps every accepted id, the newest 32, not only
    // the row's last: 77's retry after 78 and u64::MAX wrote the row is
    // still a repeat. Past 32 later ids it is forgotten.
    let retry = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        with_id(0, true, 1_700_000_995, 77),
    )
    .await
    .unwrap();
    assert_eq!(
        retry, Repeat,
        "77's retry after other records wrote the row"
    );
    for n in 0..32 {
        let at = 1_700_001_000 + n;
        let next = UserDataStore::record_offline_play(
            &store,
            uid,
            offline_id,
            with_id(4_000, false, at, 1_000 + u64::try_from(n).unwrap()),
        )
        .await
        .unwrap();
        assert!(matches!(next, Stored(_)), "record {n}: {next:?}");
    }
    let forgotten = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        with_id(4_000, false, 1_700_001_100, 77),
    )
    .await
    .unwrap();
    assert!(matches!(forgotten, Stored(_)), "77 is past the history");
    let older = UserDataStore::record_offline_play(
        &store,
        uid,
        offline_id,
        with_id(4_000, false, 1_700_000_100, 79),
    )
    .await
    .unwrap();
    assert_eq!(older, NotNewer);
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, offline_id)
            .await
            .unwrap()
            .play_count,
        4
    );

    // Live writes (ADR-0167): a progress report or a stop is applied unless
    // the stored play is more than LIVE_WRITE_SKEW_SECS newer than it; a
    // finished stop adds its play in the write itself.
    let live_id: MediaId = 9_103;
    MediaStore::put(&store, media_item(live_id, "Live Item"))
        .await
        .unwrap();
    let skew = pharos_core::LIVE_WRITE_SKEW_SECS;
    let stop = |position_ticks, finished, at| pharos_core::PlaybackStop {
        position_ticks,
        finished,
        at,
        audio_stream_index: Some(1),
        subtitle_stream_index: None,
    };
    let stored = UserItemData {
        played: true,
        play_count: 2,
        last_played_position_ticks: 0,
        is_favorite: true,
        last_played_at: 1_700_002_000,
        audio_stream_index: Some(5),
        subtitle_stream_index: Some(-1),
    };
    UserDataStore::set_user_data(&store, uid, live_id, stored)
        .await
        .unwrap();
    let live = |position_ticks, at| pharos_core::PlaybackProgress {
        position_ticks,
        at,
        audio_stream_index: None,
        subtitle_stream_index: None,
        only_if_newer: false,
    };
    let stalled = UserDataStore::record_playback_progress(
        &store,
        uid,
        live_id,
        live(7_000, 1_700_002_000 - skew - 1),
    )
    .await
    .unwrap();
    assert_eq!(stalled, stored, "a stalled live report undid a newer play");
    let behind = UserDataStore::record_playback_progress(
        &store,
        uid,
        live_id,
        live(7_000, 1_700_002_000 - skew),
    )
    .await
    .unwrap();
    assert_eq!(
        (behind.last_played_position_ticks, behind.last_played_at),
        (7_000, 1_700_002_000 - skew),
        "a replica a little behind is not silenced"
    );
    assert_eq!(
        UserDataStore::record_playback_stop(
            &store,
            uid,
            live_id,
            stop(3_000, false, 1_700_002_000 - 2 * skew - 1)
        )
        .await
        .unwrap(),
        None
    );
    let finished =
        UserDataStore::record_playback_stop(&store, uid, live_id, stop(9_000, true, 1_700_002_100))
            .await
            .unwrap();
    assert_eq!(
        finished,
        Some(UserItemData {
            play_count: 3,
            last_played_position_ticks: 0,
            last_played_at: 1_700_002_100,
            audio_stream_index: Some(1),
            ..stored
        })
    );
    let stop_fresh_id: MediaId = 9_104;
    MediaStore::put(&store, media_item(stop_fresh_id, "Fresh Item"))
        .await
        .unwrap();
    let stop_fresh = UserDataStore::record_playback_stop(
        &store,
        uid,
        stop_fresh_id,
        stop(4_000, false, 1_700_002_200),
    )
    .await
    .unwrap();
    assert_eq!(
        stop_fresh,
        Some(UserItemData {
            last_played_position_ticks: 4_000,
            last_played_at: 1_700_002_200,
            audio_stream_index: Some(1),
            ..Default::default()
        }),
        "no row yet: the stop is the row"
    );

    // Folding a copy's row into its item keeps the furthest state of the
    // two: played and favourite stay set, resume follows the later play.
    let copy_id: MediaId = 9_001;
    MediaStore::put(&store, media_item(copy_id, "Copy Of Item"))
        .await
        .unwrap();
    let copy = UserItemData {
        played: false,
        play_count: 1,
        last_played_position_ticks: 7_000,
        is_favorite: false,
        last_played_at: 1_700_001_000,
        ..Default::default()
    };
    UserDataStore::set_user_data(&store, uid, copy_id, copy)
        .await
        .unwrap();
    MediaStore::merge_user_data(&store, copy_id, item_id, FoldResume::Carry)
        .await
        .unwrap();
    MediaStore::merge_user_data(&store, copy_id, item_id, FoldResume::Carry)
        .await
        .unwrap();
    let merged = UserDataStore::get_user_data(&store, uid, item_id)
        .await
        .unwrap();
    assert_eq!(
        (merged.played, merged.play_count, merged.is_favorite),
        (true, 3, true)
    );
    assert_eq!(
        (merged.last_played_position_ticks, merged.last_played_at),
        (7_000, 1_700_001_000)
    );
    // Into a row that does not exist: nothing is written.
    MediaStore::merge_user_data(&store, copy_id, 9_999, FoldResume::Carry)
        .await
        .unwrap();
    // A double episode folded into one of its episodes: its later position
    // is in another timeline, so the item keeps its own.
    let double_id: MediaId = 9_002;
    MediaStore::put(&store, media_item(double_id, "Double Episode"))
        .await
        .unwrap();
    let double = UserItemData {
        play_count: 5,
        last_played_position_ticks: 99_000,
        last_played_at: 1_700_002_000,
        ..Default::default()
    };
    UserDataStore::set_user_data(&store, uid, double_id, double)
        .await
        .unwrap();
    MediaStore::merge_user_data(&store, double_id, item_id, FoldResume::Drop)
        .await
        .unwrap();
    let folded = UserDataStore::get_user_data(&store, uid, item_id)
        .await
        .unwrap();
    assert_eq!(folded.play_count, 5);
    assert_eq!(
        (folded.last_played_position_ticks, folded.last_played_at),
        (7_000, 1_700_001_000),
        "the play time stays the item's own, so a later fold of a copy that \
         shares its timeline still compares against it"
    );
    // Into an item with no state of its own, the position starts at zero.
    let fresh_id: MediaId = 9_003;
    MediaStore::put(&store, media_item(fresh_id, "Fresh Episode"))
        .await
        .unwrap();
    MediaStore::merge_user_data(&store, double_id, fresh_id, FoldResume::Drop)
        .await
        .unwrap();
    let fresh = UserDataStore::get_user_data(&store, uid, fresh_id)
        .await
        .unwrap();
    assert_eq!(
        (
            fresh.play_count,
            fresh.last_played_position_ticks,
            fresh.last_played_at
        ),
        (5, 0, 0)
    );
    // A copy that shares the item's timeline, played before the double,
    // still carries its resume point in.
    let single_copy_id: MediaId = 9_004;
    MediaStore::put(&store, media_item(single_copy_id, "Fresh Episode Copy"))
        .await
        .unwrap();
    let single_copy = UserItemData {
        play_count: 1,
        last_played_position_ticks: 4_000,
        last_played_at: 1_700_001_500,
        ..Default::default()
    };
    UserDataStore::set_user_data(&store, uid, single_copy_id, single_copy)
        .await
        .unwrap();
    MediaStore::merge_user_data(&store, single_copy_id, fresh_id, FoldResume::Carry)
        .await
        .unwrap();
    let carried = UserDataStore::get_user_data(&store, uid, fresh_id)
        .await
        .unwrap();
    assert_eq!(
        (carried.last_played_position_ticks, carried.last_played_at),
        (4_000, 1_700_001_500),
        "a dropped double's play time must not outrank a later carried copy"
    );

    // -----------------------------------------------------------------
    // 6. PreferenceStore
    // -----------------------------------------------------------------
    assert!(PreferenceStore::get_user_configuration(&store, uid)
        .await
        .unwrap()
        .is_none());
    PreferenceStore::set_user_configuration(&store, uid, r#"{"audio":"en"}"#)
        .await
        .unwrap();
    assert_eq!(
        PreferenceStore::get_user_configuration(&store, uid)
            .await
            .unwrap()
            .as_deref(),
        Some(r#"{"audio":"en"}"#)
    );

    PreferenceStore::set_display_preferences(
        &store,
        uid,
        "home",
        "conformance-client",
        r#"{"x":1}"#,
    )
    .await
    .unwrap();
    assert_eq!(
        PreferenceStore::get_display_preferences(&store, uid, "home", "conformance-client")
            .await
            .unwrap()
            .as_deref(),
        Some(r#"{"x":1}"#)
    );

    // UserPrefStore: absent, set, overwrite, bytes verbatim, per-user, per-key.
    let other = user_record("pref-other");
    let other_id = other.id;
    UserStore::create(&store, other).await.unwrap();
    assert!(
        UserPrefStore::get_user_pref(&store, uid, "diagnostics.opt_in")
            .await
            .unwrap()
            .is_none()
    );
    UserPrefStore::set_user_pref(&store, uid, "diagnostics.opt_in", b"true")
        .await
        .unwrap();
    UserPrefStore::set_user_pref(&store, uid, "diagnostics.opt_in", b"false")
        .await
        .unwrap();
    UserPrefStore::set_user_pref(&store, uid, "binary", &[0, 255, 1])
        .await
        .unwrap();
    assert_eq!(
        UserPrefStore::get_user_pref(&store, uid, "diagnostics.opt_in")
            .await
            .unwrap()
            .as_deref(),
        Some(&b"false"[..]),
        "a second set replaces the first"
    );
    assert_eq!(
        UserPrefStore::get_user_pref(&store, uid, "binary")
            .await
            .unwrap()
            .as_deref(),
        Some(&[0u8, 255, 1][..])
    );
    assert!(
        UserPrefStore::get_user_pref(&store, other_id, "diagnostics.opt_in")
            .await
            .unwrap()
            .is_none(),
        "one user's pref is not another's"
    );
    // One key across users in one read; a user without it is absent.
    UserPrefStore::set_user_pref(&store, other_id, "binary", b"theirs")
        .await
        .unwrap();
    // A persistent postgres keeps earlier runs' rows, so only this run's
    // two users are compared.
    let mut by_key = UserPrefStore::user_prefs_for_key(&store, "binary")
        .await
        .unwrap();
    by_key.retain(|(u, _)| *u == uid || *u == other_id);
    by_key.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        by_key,
        vec![(uid, vec![0u8, 255, 1]), (other_id, b"theirs".to_vec())]
    );
    assert!(
        UserPrefStore::user_prefs_for_key(&store, "diagnostics.opt_in")
            .await
            .unwrap()
            .iter()
            .filter(|(u, _)| *u == uid || *u == other_id)
            .map(|(u, v)| (*u, v.as_slice()))
            .eq([(uid, &b"false"[..])]),
        "only the user who set it is listed, with the latest value"
    );
    // Deleted once: the second delete finds nothing.
    assert!(UserPrefStore::delete_user_pref(&store, other_id, "binary")
        .await
        .unwrap());
    assert!(!UserPrefStore::delete_user_pref(&store, other_id, "binary")
        .await
        .unwrap());
    assert!(UserPrefStore::get_user_pref(&store, other_id, "binary")
        .await
        .unwrap()
        .is_none());

    // -----------------------------------------------------------------
    // 7. GenreStore / TagStore / PersonStore / StudioStore
    // -----------------------------------------------------------------
    GenreStore::link_item_genres(&store, item_id, &["Sci-Fi".to_string()])
        .await
        .unwrap();
    let genre_counts = GenreStore::genres_with_counts(&store).await.unwrap();
    assert!(genre_counts
        .iter()
        .any(|g| g.genre.name == "Sci-Fi" && g.item_count >= 1));
    let genre_item_ids = GenreStore::item_ids_for_genre(&store, &genre_wire_id("Sci-Fi"))
        .await
        .unwrap();
    assert!(genre_item_ids.contains(&item_id));

    TagStore::link_item_tags(&store, item_id, &["conformance-tag".to_string()])
        .await
        .unwrap();
    let tag_counts = TagStore::tags_with_counts(&store).await.unwrap();
    assert!(tag_counts
        .iter()
        .any(|t| t.tag.name == "conformance-tag" && t.item_count >= 1));
    let tag_item_ids = TagStore::item_ids_for_tag(&store, &tag_wire_id("conformance-tag"))
        .await
        .unwrap();
    assert!(tag_item_ids.contains(&item_id));
    let tags_for_item = TagStore::tags_for_item(&store, item_id).await.unwrap();
    assert!(tags_for_item.iter().any(|t| t.name == "conformance-tag"));

    let person = PersonRef {
        name: "Conformance Actor".into(),
        kind: PersonKind::Actor,
        ..Default::default()
    };
    let guest = PersonRef {
        name: "Conformance Guest".into(),
        kind: PersonKind::GuestStar,
        character: Some("Stranger".into()),
        ..Default::default()
    };
    let person = PersonRef {
        character: Some("Hero".into()),
        sort_order: Some(0),
        ..person
    };
    let director = PersonRef {
        name: "Conformance Director".into(),
        kind: PersonKind::Director,
        role: Some("Director".into()),
        ..Default::default()
    };
    let accented = PersonRef {
        name: "Élodie Conformance".into(),
        kind: PersonKind::GuestStar,
        ..Default::default()
    };
    PersonStore::link_item_people(
        &store,
        item_id,
        &[person.clone(), guest, director, accented],
    )
    .await
    .unwrap();
    let person_counts = PersonStore::people_with_counts(&store).await.unwrap();
    assert!(person_counts
        .iter()
        .any(|p| p.person.name == "Conformance Actor" && p.item_count >= 1));
    let person_item_ids =
        PersonStore::item_ids_for_person(&store, &person_wire_id("Conformance Actor"))
            .await
            .unwrap();
    assert!(person_item_ids.contains(&item_id));
    let people_for_item = PersonStore::people_for_item(&store, item_id).await.unwrap();
    assert!(people_for_item
        .iter()
        .any(|p| p.name == "Conformance Actor"));
    // A show's cast is built from its episodes' actor credits only.
    let credits = PersonStore::actor_credits_for_items(&store, &[item_id])
        .await
        .unwrap();
    assert_eq!(credits.len(), 1, "{credits:?}");
    assert_eq!(credits[0].0, item_id);
    assert_eq!(credits[0].1.name, "Conformance Actor");
    assert_eq!(credits[0].1.character.as_deref(), Some("Hero"));
    assert!(PersonStore::actor_credits_for_items(&store, &[])
        .await
        .unwrap()
        .is_empty());
    // A person's page lists their credits with who they play, guest spots included.
    let guest_credits =
        PersonStore::credits_for_person(&store, &person_wire_id("Conformance Guest"))
            .await
            .unwrap();
    assert_eq!(guest_credits.len(), 1, "{guest_credits:?}");
    assert_eq!(guest_credits[0].0, item_id);
    assert_eq!(guest_credits[0].1.kind, PersonKind::GuestStar);
    assert_eq!(guest_credits[0].1.character.as_deref(), Some("Stranger"));
    assert!(
        PersonStore::credits_for_person(&store, &person_wire_id("Nobody Credited"))
            .await
            .unwrap()
            .is_empty()
    );
    // Actors are found by every word of their name, crew left out.
    let named = |words: &[&str], limit| {
        let words: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
        let store = &store;
        async move {
            PersonStore::actors_named(store, &words, limit)
                .await
                .unwrap()
                .into_iter()
                .map(|p| p.name)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        named(&["conformance"], 10).await,
        [
            "Conformance Actor",
            "Conformance Guest",
            "Élodie Conformance"
        ],
        "the director is not an actor"
    );
    assert!(
        named(&["élodie"], 10)
            .await
            .contains(&"Élodie Conformance".to_owned()),
        "a capital outside ASCII is still found"
    );
    assert_eq!(named(&["GUEST", "conf"], 10).await, ["Conformance Guest"]);
    assert_eq!(named(&["conformance"], 1).await.len(), 1);
    assert!(
        named(&["conf%"], 10).await.is_empty(),
        "a % is matched literally"
    );
    assert!(named(&[], 10).await.is_empty());
    // A person's provider details are kept, and replaced whole.
    // A fresh id per run, so a persistent postgres starts with none kept.
    let lead = person_wire_id(&format!("Details Probe {}", UserId::new().0.simple()));
    assert_eq!(
        PersonStore::person_details(&store, &lead).await.unwrap(),
        None
    );
    let details = pharos_core::PersonDetails {
        biography: Some("Born by the sea.".into()),
        birth_date: Some("1970-01-02".into()),
        imdb_id: Some("nm0000001".into()),
        wikidata_id: Some("Q42".into()),
        fetched_at: 1_700_000_000,
        ..Default::default()
    };
    PersonStore::put_person_details(&store, &lead, &details)
        .await
        .unwrap();
    assert_eq!(
        PersonStore::person_details(&store, &lead).await.unwrap(),
        Some(details)
    );
    let nothing = pharos_core::PersonDetails {
        fetched_at: 1_800_000_000,
        ..Default::default()
    };
    PersonStore::put_person_details(&store, &lead, &nothing)
        .await
        .unwrap();
    assert_eq!(
        PersonStore::person_details(&store, &lead).await.unwrap(),
        Some(nothing)
    );

    StudioStore::link_item_studios(&store, item_id, &["Conformance Studio".to_string()])
        .await
        .unwrap();
    let studio_counts = StudioStore::studios_with_counts(&store).await.unwrap();
    assert!(studio_counts
        .iter()
        .any(|s| s.studio.name == "Conformance Studio" && s.item_count >= 1));
    let studio_item_ids =
        StudioStore::item_ids_for_studio(&store, &studio_wire_id("Conformance Studio"))
            .await
            .unwrap();
    assert!(studio_item_ids.contains(&item_id));
    let studios_for_item = StudioStore::studios_for_item(&store, item_id)
        .await
        .unwrap();
    assert!(studios_for_item
        .iter()
        .any(|s| s.name == "Conformance Studio"));

    // -----------------------------------------------------------------
    // 8. LibraryStore
    // -----------------------------------------------------------------
    let lib_wire_id = "deadbeefdeadbeefdeadbeefdeadbeef";
    LibraryStore::upsert_library(
        &store,
        "Conformance Library",
        "/media/conformance",
        LibraryKind::Movies,
        lib_wire_id,
    )
    .await
    .unwrap();
    let libraries = LibraryStore::libraries(&store).await.unwrap();
    assert!(libraries
        .iter()
        .any(|l| l.wire_id == lib_wire_id && l.name == "Conformance Library"));
    let assigned = LibraryStore::backfill_library_ids(&store).await.unwrap();
    assert!(
        assigned.assigned >= 1,
        "backfill must assign at least the conformance item"
    );
    let again = LibraryStore::backfill_library_ids(&store).await.unwrap();
    assert_eq!(
        again.changed, 0,
        "a repeat backfill over an unchanged library rewrites no row"
    );
    let lib_item_ids = LibraryStore::item_ids_for_library(&store, lib_wire_id)
        .await
        .unwrap();
    assert!(lib_item_ids.contains(&item_id));
    assert!(LibraryStore::library_has_items(&store, lib_wire_id)
        .await
        .unwrap());
    assert!(
        !LibraryStore::library_has_items(&store, "0123456789abcdef0123456789abcdef")
            .await
            .unwrap(),
        "an unknown library has no items"
    );
    assert_eq!(
        LibraryStore::library_wire_id_of(&store, item_id)
            .await
            .unwrap()
            .as_deref(),
        Some(lib_wire_id)
    );
    assert_eq!(
        LibraryStore::library_wire_id_of(&store, item_id + 1_000_000)
            .await
            .unwrap(),
        None,
        "an unknown item belongs to no library"
    );

    // -----------------------------------------------------------------
    // 9. CollectionStore / PlaylistStore
    // -----------------------------------------------------------------
    let collection = CollectionStore::create_collection(&store, "Conformance Box", &[item_id])
        .await
        .unwrap();
    assert_eq!(collection.wire_id, collection_wire_id("Conformance Box"));
    let coll_counts = CollectionStore::collections_with_counts(&store)
        .await
        .unwrap();
    assert!(coll_counts
        .iter()
        .any(|c| c.collection.name == "Conformance Box" && c.item_count == 1));
    let coll_by_wire = CollectionStore::collection_by_wire_id(&store, &collection.wire_id)
        .await
        .unwrap();
    assert!(coll_by_wire.is_some());
    let coll_items = CollectionStore::collection_items(&store, &collection.wire_id)
        .await
        .unwrap();
    assert_eq!(coll_items, vec![item_id]);

    let owner_id = uid.0.simple().to_string();
    let playlist = PlaylistStore::create_playlist(
        &store,
        "Conformance Playlist",
        Some(owner_id.as_str()),
        "Video",
        &[item_id],
    )
    .await
    .unwrap();
    assert_eq!(playlist.name, "Conformance Playlist");
    let playlist_by_wire = PlaylistStore::playlist_by_wire_id(&store, &playlist.wire_id)
        .await
        .unwrap();
    assert!(playlist_by_wire.is_some());
    let entries = PlaylistStore::playlist_entries(&store, &playlist.wire_id)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].item_id, item_id);
    let owned = PlaylistStore::playlists_for_owner(&store, Some(owner_id.as_str()))
        .await
        .unwrap();
    assert!(owned.iter().any(|p| p.wire_id == playlist.wire_id));
    // The capped append counts and writes in one transaction: past the cap
    // it writes nothing and names what the playlist holds (CR #1618).
    assert_eq!(
        PlaylistStore::add_playlist_items_within(&store, &playlist.wire_id, &[item_id, item_id], 2)
            .await
            .unwrap(),
        Some(Err(1))
    );
    assert_eq!(
        PlaylistStore::add_playlist_items_within(&store, &playlist.wire_id, &[item_id], 2)
            .await
            .unwrap(),
        Some(Ok(1))
    );
    let entries = PlaylistStore::playlist_entries(&store, &playlist.wire_id)
        .await
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0].entry_id, entries[1].entry_id);
    assert_eq!(
        PlaylistStore::add_playlist_items_within(&store, "no-such-playlist", &[item_id], 9)
            .await
            .unwrap(),
        None
    );

    // -----------------------------------------------------------------
    // 10. TranscodeSessionStore (Phase B1 failover breadcrumb)
    // -----------------------------------------------------------------
    let psid = "conformance-play-session";
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 0)
            .await
            .unwrap()
            .is_none(),
        "unknown play session must be None"
    );
    let sess = PersistedTranscodeSession {
        media_id: item_id,
        decision_json: r#"{"Transcode":{"target_container":"mp4"}}"#.into(),
        source_probe_json: r#"{"container":"mkv"}"#.into(),
        // Distinct from sess2's, so the round-trip below proves this column is
        // actually stored and re-read rather than defaulted.
        burn_subtitle_indices_json: "[3,7]".into(),
        holder: Some(pharos_core::SessionHolder {
            user_id: pharos_core::UserId::new(),
            token_id: "holder-token-id".into(),
        }),
    };
    TranscodeSessionStore::upsert_transcode_session(&store, psid, &sess, 100)
        .await
        .unwrap();
    let got = TranscodeSessionStore::get_transcode_session(&store, psid, 0)
        .await
        .unwrap()
        .expect("session must round-trip");
    assert_eq!(got, sess);

    // Upsert overwrites payload + bumps updated_at.
    let sess2 = PersistedTranscodeSession {
        media_id: item_id,
        decision_json: r#"{"DirectPlay":null}"#.into(),
        source_probe_json: r#"{"container":"mp4"}"#.into(),
        burn_subtitle_indices_json: "[]".into(),
        // Overwriting with no holder clears it rather than keeping sess's.
        holder: None,
    };
    TranscodeSessionStore::upsert_transcode_session(&store, psid, &sess2, 200)
        .await
        .unwrap();
    assert_eq!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 0)
            .await
            .unwrap()
            .unwrap(),
        sess2,
        "upsert must overwrite an existing play session"
    );
    // A row last written before the caller's cutoff reads as absent.
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 201)
            .await
            .unwrap()
            .is_none(),
        "a row written before the cutoff must not be returned"
    );
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 200)
            .await
            .unwrap()
            .is_some()
    );

    // Prune below the row's updated_at (200) is a no-op; above it removes.
    let pruned_none = TranscodeSessionStore::prune_transcode_sessions(&store, 150)
        .await
        .unwrap();
    assert_eq!(
        pruned_none, 0,
        "prune cutoff below updated_at removes nothing"
    );
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 0)
            .await
            .unwrap()
            .is_some()
    );
    let pruned = TranscodeSessionStore::prune_transcode_sessions(&store, 300)
        .await
        .unwrap();
    assert_eq!(pruned, 1, "prune cutoff above updated_at removes the row");
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 0)
            .await
            .unwrap()
            .is_none()
    );

    // Explicit remove path (re-insert, then delete).
    TranscodeSessionStore::upsert_transcode_session(&store, psid, &sess, 400)
        .await
        .unwrap();
    TranscodeSessionStore::remove_transcode_session(&store, psid)
        .await
        .unwrap();
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 0)
            .await
            .unwrap()
            .is_none()
    );

    // Holder update touches an existing row only (B1397 + B256): a session
    // another replica stopped must not be recreated by a late rebind.
    let rebound = pharos_core::SessionHolder {
        user_id: pharos_core::UserId::new(),
        token_id: "rebound-token-id".into(),
    };
    assert!(
        !TranscodeSessionStore::update_transcode_session_holder(&store, psid, &rebound, 500, None)
            .await
            .unwrap(),
        "no row: the update reports false"
    );
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, psid, 0)
            .await
            .unwrap()
            .is_none(),
        "no row: the update must not create one"
    );
    TranscodeSessionStore::upsert_transcode_session(&store, psid, &sess, 600)
        .await
        .unwrap();
    assert!(
        TranscodeSessionStore::update_transcode_session_holder(&store, psid, &rebound, 700, None)
            .await
            .unwrap(),
        "existing row: the update reports true"
    );
    let got = TranscodeSessionStore::get_transcode_session(&store, psid, 700)
        .await
        .unwrap()
        .expect("row survives the holder update with updated_at stamped");
    assert_eq!(got.holder, Some(rebound.clone()));
    assert_eq!(got.decision_json, sess.decision_json, "payload untouched");
    TranscodeSessionStore::remove_transcode_session(&store, psid)
        .await
        .unwrap();

    // -----------------------------------------------------------------
    // 10a. Play-session leases (B1490, migration 0082). A renewal takes a
    // session over only after its grant let it go or its lease lapsed, and
    // a grant the session moved on from can no longer renew, rebind, let go
    // or stop it. Fresh ids per run: postgres persists across runs.
    // -----------------------------------------------------------------
    let lease_psid = format!("lease-{}", UserId::new().0.simple());
    let lease_psid = lease_psid.as_str();
    let lease_holder = sess.holder.clone().expect("conformance row has a holder");
    let renewing = pharos_core::SessionHolder {
        user_id: lease_holder.user_id,
        token_id: "renewing-token-id".into(),
    };
    let stranger = pharos_core::SessionHolder {
        user_id: UserId::new(),
        token_id: "stranger-token-id".into(),
    };
    assert_eq!(
        TranscodeSessionStore::lease_transcode_session(&store, lease_psid, "", 1_030)
            .await
            .unwrap(),
        None,
        "no row: nothing to lease"
    );
    TranscodeSessionStore::upsert_transcode_session(&store, lease_psid, &sess, 1_000)
        .await
        .unwrap();
    // `since`: the oldest `updated_at` a takeover accepts as still live.
    let take_over_since =
        |holder: &pharos_core::SessionHolder, source: &'static str, now: i64, since: i64| {
            let holder = holder.clone();
            let store = &store;
            async move {
                TranscodeSessionStore::take_over_transcode_session(
                    store,
                    lease_psid,
                    source,
                    &holder,
                    now,
                    since,
                    now + 30,
                )
                .await
                .unwrap()
            }
        };
    let take_over = |holder: &pharos_core::SessionHolder, source: &'static str, now: i64| {
        take_over_since(holder, source, now, 900)
    };
    // The source the takeover asks for, on a row no grant ever claimed, so
    // only the `grant_epoch > 0` guard can refuse it.
    exec(format!(
        "UPDATE transcode_sessions SET grant_source = '' WHERE play_session_id = '{lease_psid}'"
    ))
    .await;
    assert_eq!(
        take_over(&renewing, "", 1_001).await,
        None,
        "a session no grant ever claimed is never taken over"
    );
    let first = TranscodeSessionStore::lease_transcode_session(&store, lease_psid, "", 1_030)
        .await
        .unwrap()
        .expect("the first claim");
    assert_eq!(first, 1);
    assert_eq!(
        TranscodeSessionStore::lease_transcode_session(&store, lease_psid, "", 1_030)
            .await
            .unwrap(),
        None,
        "a claimed session is not claimed again"
    );
    assert_eq!(
        take_over(&renewing, "", 1_010).await,
        None,
        "refused while the lease runs"
    );
    assert!(
        TranscodeSessionStore::renew_transcode_session_lease(&store, lease_psid, first, 1_060)
            .await
            .unwrap(),
        "its grant renews it"
    );
    assert_eq!(
        take_over(&renewing, "", 1_040).await,
        None,
        "refused while the renewed lease runs"
    );
    assert_eq!(
        take_over(&renewing, "an-edition", 1_061).await,
        None,
        "another file's renewal is refused"
    );
    assert_eq!(
        take_over(&stranger, "", 1_061).await,
        None,
        "another user's renewal is refused"
    );
    assert_eq!(
        take_over(&renewing, "", 1_060).await,
        None,
        "refused at the lease's last second: it lapses only after it"
    );
    assert_eq!(
        take_over_since(&renewing, "", 1_061, 1_001).await,
        None,
        "refused once the row is older than the takeover's cutoff, lapsed or not"
    );
    let second = take_over_since(&renewing, "", 1_061, 1_000)
        .await
        .expect("a lapsed lease on a row as fresh as the cutoff is taken over");
    assert!(second > first);
    let got = TranscodeSessionStore::get_transcode_session(&store, lease_psid, 1_061)
        .await
        .unwrap()
        .expect("the taken-over row");
    assert_eq!(
        got.holder,
        Some(renewing.clone()),
        "it answers to the renewal"
    );
    assert_eq!(
        take_over(&renewing, "", 1_062).await,
        None,
        "a second renewal is refused while the new lease runs"
    );
    // The grant it moved on from is fenced out of every write.
    assert!(
        !TranscodeSessionStore::renew_transcode_session_lease(&store, lease_psid, first, 2_000)
            .await
            .unwrap(),
        "an old grant cannot renew"
    );
    assert!(
        !TranscodeSessionStore::update_transcode_session_holder(
            &store,
            lease_psid,
            &lease_holder,
            1_063,
            Some(first)
        )
        .await
        .unwrap(),
        "an old grant cannot rebind"
    );
    assert!(
        !TranscodeSessionStore::release_transcode_session_lease(&store, lease_psid, first)
            .await
            .unwrap(),
        "an old grant cannot let it go"
    );
    assert!(
        !TranscodeSessionStore::remove_transcode_session_at(&store, lease_psid, first)
            .await
            .unwrap(),
        "an old grant cannot stop it"
    );
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, lease_psid, 0)
            .await
            .unwrap()
            .is_some(),
        "the fenced writes left the session running"
    );
    // A grant that lets it go hands it over at once, and cannot renew after.
    assert!(
        TranscodeSessionStore::release_transcode_session_lease(&store, lease_psid, second)
            .await
            .unwrap()
    );
    assert!(
        !TranscodeSessionStore::renew_transcode_session_lease(&store, lease_psid, second, 2_000)
            .await
            .unwrap(),
        "a lease let go is not renewed"
    );
    let third = take_over(&renewing, "", 1_063)
        .await
        .expect("a lease let go is taken over before it would lapse");
    assert!(third > second);
    assert!(
        TranscodeSessionStore::update_transcode_session_holder(
            &store,
            lease_psid,
            &renewing,
            1_064,
            Some(third)
        )
        .await
        .unwrap(),
        "the current grant rebinds"
    );
    assert!(
        TranscodeSessionStore::remove_transcode_session_at(&store, lease_psid, third)
            .await
            .unwrap(),
        "the current grant stops it"
    );
    assert!(
        TranscodeSessionStore::get_transcode_session(&store, lease_psid, 0)
            .await
            .unwrap()
            .is_none()
    );
    // The removal remembers the epoch it ended the session at, so a stop
    // whose answer was lost, retried by the same grant, can tell it ended it.
    assert_eq!(
        TranscodeSessionStore::transcode_session_end(&store, lease_psid)
            .await
            .unwrap(),
        Some(third),
        "the stop remembers the epoch it ended the session at"
    );
    // Every removal of a claimed row remembers it: the session cap's
    // eviction (a plain removal) and its trim, at the epoch the row was at.
    let capped = format!("capped-{}", UserId::new().0.simple());
    TranscodeSessionStore::upsert_transcode_session(&store, &capped, &sess, 1_100)
        .await
        .unwrap();
    assert_eq!(
        TranscodeSessionStore::lease_transcode_session(&store, &capped, "", 1_130)
            .await
            .unwrap(),
        Some(1)
    );
    TranscodeSessionStore::remove_transcode_session(&store, &capped)
        .await
        .unwrap();
    assert_eq!(
        TranscodeSessionStore::transcode_session_end(&store, &capped)
            .await
            .unwrap(),
        Some(1),
        "an eviction remembers the claimed row's epoch"
    );
    let trim_owner = UserId::new();
    let trimmed_row = PersistedTranscodeSession {
        holder: Some(pharos_core::SessionHolder {
            user_id: trim_owner,
            token_id: "trimmed-token-id".into(),
        }),
        ..sess.clone()
    };
    let (trimmed, kept) = (
        format!("trimmed-{}", trim_owner.0.simple()),
        format!("kept-{}", trim_owner.0.simple()),
    );
    TranscodeSessionStore::upsert_transcode_session(&store, &trimmed, &trimmed_row, 1_200)
        .await
        .unwrap();
    TranscodeSessionStore::lease_transcode_session(&store, &trimmed, "", 1_230)
        .await
        .unwrap();
    TranscodeSessionStore::upsert_transcode_session(&store, &kept, &trimmed_row, 1_201)
        .await
        .unwrap();
    assert_eq!(
        TranscodeSessionStore::trim_transcode_sessions_for_holder(&store, trim_owner, &kept, 1, 0)
            .await
            .unwrap(),
        vec![trimmed.clone()]
    );
    assert_eq!(
        TranscodeSessionStore::transcode_session_end(&store, &trimmed)
            .await
            .unwrap(),
        Some(1),
        "a trim remembers the claimed row's epoch"
    );
    // A row no grant ever claimed is removed with nothing remembered.
    let unclaimed = format!("unclaimed-{}", UserId::new().0.simple());
    TranscodeSessionStore::upsert_transcode_session(&store, &unclaimed, &sess, 1_300)
        .await
        .unwrap();
    TranscodeSessionStore::remove_transcode_session(&store, &unclaimed)
        .await
        .unwrap();
    assert_eq!(
        TranscodeSessionStore::transcode_session_end(&store, &unclaimed)
            .await
            .unwrap(),
        None,
        "an unclaimed row leaves nothing to remember"
    );
    // A grant whose first lease errored is fenced at epoch 1 while its row
    // is still at 0: its stop records the grant's epoch, not the row's.
    let never_leased = format!("never-leased-{}", UserId::new().0.simple());
    TranscodeSessionStore::upsert_transcode_session(&store, &never_leased, &sess, 1_300)
        .await
        .unwrap();
    assert!(
        TranscodeSessionStore::remove_transcode_session_at(&store, &never_leased, 1)
            .await
            .unwrap()
    );
    assert_eq!(
        TranscodeSessionStore::transcode_session_end(&store, &never_leased)
            .await
            .unwrap(),
        Some(1),
        "a fenced stop remembers the stopping grant's epoch"
    );
    // The retention prune remembers a claimed row it removes, as any
    // removal does.
    let aged = format!("aged-{}", UserId::new().0.simple());
    TranscodeSessionStore::upsert_transcode_session(&store, &aged, &sess, 1_300)
        .await
        .unwrap();
    let aged_epoch = TranscodeSessionStore::lease_transcode_session(&store, &aged, "", 1_330)
        .await
        .unwrap()
        .expect("leased");
    assert!(
        TranscodeSessionStore::prune_transcode_sessions(&store, 1_301)
            .await
            .unwrap()
            >= 1
    );
    assert_eq!(
        TranscodeSessionStore::transcode_session_end(&store, &aged)
            .await
            .unwrap(),
        Some(aged_epoch),
        "the prune remembers the claimed row's epoch"
    );
    // The prune forgets the removals with the sessions.
    TranscodeSessionStore::prune_transcode_sessions(&store, i64::MAX)
        .await
        .unwrap();
    assert_eq!(
        TranscodeSessionStore::transcode_session_end(&store, lease_psid)
            .await
            .unwrap(),
        None,
        "the prune forgets what it remembered"
    );

    // -----------------------------------------------------------------
    // 10b. TranscodeSessionStore::trim_transcode_sessions_for_holder (B279)
    // A holder's live rows are bounded in the durable store, not only in
    // one replica's memory. Fresh ids per run: postgres persists across runs.
    // -----------------------------------------------------------------
    let trim_user = UserId::new();
    let other_user = UserId::new();
    let tag = trim_user.0.simple().to_string();
    let row_for = |user: UserId| PersistedTranscodeSession {
        media_id: item_id,
        decision_json: r#"{"Transcode":{"target_container":"mp4"}}"#.into(),
        source_probe_json: r#"{"container":"mkv"}"#.into(),
        burn_subtitle_indices_json: "[]".into(),
        holder: Some(pharos_core::SessionHolder {
            user_id: user,
            token_id: "trim-token-id".into(),
        }),
    };
    let (trim_row, other_row) = (row_for(trim_user), row_for(other_user));
    let trim_ids: Vec<String> = (0..34).map(|i| format!("trim-{tag}-{i:02}")).collect();
    for (i, id) in trim_ids.iter().enumerate() {
        let ts = 1000 + i as i64;
        TranscodeSessionStore::upsert_transcode_session(&store, id, &trim_row, ts)
            .await
            .unwrap();
    }
    for i in 0..3 {
        let id = format!("trim-other-{tag}-{i}");
        TranscodeSessionStore::upsert_transcode_session(&store, &id, &other_row, 1000 + i)
            .await
            .unwrap();
    }
    // Written before the cutoff below: not live, so neither counted nor trimmed.
    let stale_id = format!("trim-stale-{tag}");
    TranscodeSessionStore::upsert_transcode_session(&store, &stale_id, &trim_row, 10)
        .await
        .unwrap();

    let newest = trim_ids.last().unwrap();
    let trimmed = TranscodeSessionStore::trim_transcode_sessions_for_holder(
        &store, trim_user, newest, 32, 500,
    )
    .await
    .unwrap();
    assert_eq!(
        trimmed,
        trim_ids[..2].to_vec(),
        "34 live rows trimmed to 32 must remove exactly the two oldest, oldest first"
    );
    for id in &trim_ids[..2] {
        assert!(
            TranscodeSessionStore::get_transcode_session(&store, id, 0)
                .await
                .unwrap()
                .is_none(),
            "a trimmed row must no longer authorize"
        );
    }
    for id in trim_ids[2..].iter().chain(std::iter::once(&stale_id)) {
        assert!(
            TranscodeSessionStore::get_transcode_session(&store, id, 0)
                .await
                .unwrap()
                .is_some(),
            "an untrimmed row ({id}) must survive the trim"
        );
    }
    for i in 0..3 {
        let id = format!("trim-other-{tag}-{i}");
        assert!(
            TranscodeSessionStore::get_transcode_session(&store, &id, 0)
                .await
                .unwrap()
                .is_some(),
            "another holder's rows must be untouched"
        );
    }
    let again = TranscodeSessionStore::trim_transcode_sessions_for_holder(
        &store, trim_user, newest, 32, 500,
    )
    .await
    .unwrap();
    assert!(again.is_empty(), "a repeated trim must be a no-op");

    // -----------------------------------------------------------------
    // 11. SyncGroupStore (Phase B4 group-survives-deploy snapshot)
    // -----------------------------------------------------------------
    let gid = "conformance-sync-group";
    assert!(
        SyncGroupStore::get_sync_group(&store, gid)
            .await
            .unwrap()
            .is_none(),
        "unknown sync group must be None"
    );
    assert!(
        SyncGroupStore::list_sync_groups(&store)
            .await
            .unwrap()
            .iter()
            .all(|g| g.group_id != gid),
        "unknown group must not appear in the list"
    );
    let group = PersistedSyncGroup {
        group_id: gid.to_string(),
        epoch_unix_ms: 1_700_000_000_000,
        state_json: r#"{"leader":"m1","playback":"idle"}"#.into(),
        updated_at: 100,
    };
    SyncGroupStore::upsert_sync_group(&store, &group, 100)
        .await
        .unwrap();
    let got = SyncGroupStore::get_sync_group(&store, gid)
        .await
        .unwrap()
        .expect("group must round-trip");
    assert_eq!(got, group);
    assert!(
        SyncGroupStore::list_sync_groups(&store)
            .await
            .unwrap()
            .iter()
            .any(|g| g.group_id == gid && g.epoch_unix_ms == 1_700_000_000_000),
        "persisted group must appear in the list with its epoch"
    );

    // Upsert overwrites the blob + epoch + bumps updated_at.
    let group2 = PersistedSyncGroup {
        group_id: gid.to_string(),
        epoch_unix_ms: 1_700_000_500_000,
        state_json: r#"{"leader":"m2","playback":{"playing":{"position_ms":42}}}"#.into(),
        updated_at: 200,
    };
    SyncGroupStore::upsert_sync_group(&store, &group2, 200)
        .await
        .unwrap();
    assert_eq!(
        SyncGroupStore::get_sync_group(&store, gid)
            .await
            .unwrap()
            .unwrap(),
        group2,
        "upsert must overwrite an existing group snapshot"
    );

    // Prune below the row's updated_at (200) is a no-op; above it removes.
    let pruned_none = SyncGroupStore::prune_sync_groups(&store, 150)
        .await
        .unwrap();
    assert_eq!(
        pruned_none, 0,
        "prune cutoff below updated_at removes nothing"
    );
    assert!(SyncGroupStore::get_sync_group(&store, gid)
        .await
        .unwrap()
        .is_some());
    let pruned = SyncGroupStore::prune_sync_groups(&store, 300)
        .await
        .unwrap();
    assert_eq!(pruned, 1, "prune cutoff above updated_at removes the row");
    assert!(SyncGroupStore::get_sync_group(&store, gid)
        .await
        .unwrap()
        .is_none());

    // Explicit remove path (re-insert, then delete).
    SyncGroupStore::upsert_sync_group(&store, &group, 400)
        .await
        .unwrap();
    SyncGroupStore::remove_sync_group(&store, gid)
        .await
        .unwrap();
    assert!(SyncGroupStore::get_sync_group(&store, gid)
        .await
        .unwrap()
        .is_none());

    // -----------------------------------------------------------------
    // SeriesMetadataStore (T9-series). series_needing_match aggregates
    // media_items.series_year (INT4 on postgres) — this section exercises the
    // exact query that a strict-typed backend rejects if the decode type is
    // wrong, so the two engines are proven at parity, not just "it compiles".
    // -----------------------------------------------------------------
    let mut ep = media_item(MediaId::from(9_100_001u64), "Series Ep");
    ep.kind = MediaKind::Episode;
    ep.series = Some(SeriesInfo {
        series_name: "Conformance Show".into(),
        season_number: Some(1),
        episode_number: Some(1),
        series_folder: Some("/media/conformance/Conformance Show (2001)".into()),
        series_year: Some(2001),
        series_key: None,
    });
    MediaStore::put(&store, ep).await.unwrap();

    let need = SeriesMetadataStore::series_needing_match(&store, 10, i64::MAX)
        .await
        .unwrap();
    let cand = need
        .iter()
        .find(|c| c.series_key == "/media/conformance/Conformance Show (2001)")
        .expect("the episode's show is eligible for enrichment");
    assert_eq!(cand.series_name, "Conformance Show");
    assert_eq!(cand.series_year, Some(2001));

    SeriesMetadataStore::upsert_series_metadata(
        &store,
        SeriesMetadata {
            series_key: "/media/conformance/Conformance Show (2001)".into(),
            series_name: "Conformance Show".into(),
            match_source: Some("search".into()),
            overview: Some("A show.".into()),
            genres: vec!["Drama".into()],
            metadata_refreshed_at: Some(1_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let got = SeriesMetadataStore::series_metadata_by_keys(
        &store,
        &["/media/conformance/Conformance Show (2001)".to_string()],
    )
    .await
    .unwrap();
    let m = got
        .get("/media/conformance/Conformance Show (2001)")
        .expect("upserted show reads back");
    assert_eq!(m.overview.as_deref(), Some("A show."));
    assert_eq!(m.genres, vec!["Drama".to_string()]);
    // Now enriched within the TTL → no longer eligible.
    let need2 = SeriesMetadataStore::series_needing_match(&store, 10, 500)
        .await
        .unwrap();
    assert!(!need2
        .iter()
        .any(|c| c.series_key == "/media/conformance/Conformance Show (2001)"));

    // -----------------------------------------------------------------
    // RatingsStore (B341): shows lead the due list, a film carries its IMDb
    // id, and a lookup's scores survive a rescan's put and a re-enrichment's
    // upsert, because neither names the ratings columns.
    // -----------------------------------------------------------------
    let show_key = "/media/conformance/Conformance Show (2001)".to_string();
    let mut film = media_item(9501, "Rated Film");
    film.metadata.production_year = Some(1999);
    film.metadata.provider_ids.imdb = Some("tt9300001".into());
    MediaStore::put(&store, film.clone()).await.unwrap();
    let due = RatingsStore::needing_ratings(&store, 1000, 500)
        .await
        .unwrap();
    let show_at = due
        .iter()
        .position(|d| d.target == RatingsTarget::Series(show_key.clone()))
        .expect("the show is due");
    let film_due = due
        .iter()
        .find(|d| d.target == RatingsTarget::Item(9501))
        .expect("the film is due");
    assert!(
        due.iter()
            .take(show_at)
            .all(|d| matches!(d.target, RatingsTarget::Series(_))),
        "shows come before films"
    );
    assert_eq!(film_due.imdb_id.as_deref(), Some("tt9300001"));
    assert_eq!(film_due.title, "Rated Film");
    assert_eq!(film_due.year, Some(1999));
    let show_due = &due[show_at];
    assert_eq!(show_due.title, "Conformance Show");
    assert_eq!(show_due.year, Some(2001));
    assert_eq!(show_due.imdb_id, None);

    let scores = ExternalRatings {
        imdb: Some(8.7),
        tomatometer: Some(83),
    };
    RatingsStore::set_ratings(&store, &RatingsTarget::Item(9501), scores, 1_000)
        .await
        .unwrap();
    RatingsStore::set_ratings(
        &store,
        &RatingsTarget::Series(show_key.clone()),
        scores,
        1_000,
    )
    .await
    .unwrap();
    let due = RatingsStore::needing_ratings(&store, 1000, 500)
        .await
        .unwrap();
    assert!(!due.iter().any(|d| d.target == RatingsTarget::Item(9501)));
    assert!(!due
        .iter()
        .any(|d| d.target == RatingsTarget::Series(show_key.clone())));
    let due = RatingsStore::needing_ratings(&store, 1000, 2_000)
        .await
        .unwrap();
    assert!(
        due.iter().any(|d| d.target == RatingsTarget::Item(9501)),
        "due again after the TTL"
    );

    MediaStore::put(&store, film).await.unwrap();
    let got = MediaStore::get(&store, 9501).await.unwrap();
    assert_eq!(
        got.metadata.ratings, scores,
        "a rescan's put keeps the scores"
    );
    SeriesMetadataStore::upsert_series_metadata(
        &store,
        SeriesMetadata {
            series_key: show_key.clone(),
            series_name: "Conformance Show".into(),
            match_source: Some("search".into()),
            metadata_refreshed_at: Some(1_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let got = SeriesMetadataStore::series_metadata_by_keys(&store, std::slice::from_ref(&show_key))
        .await
        .unwrap();
    assert_eq!(
        got[&show_key].ratings, scores,
        "a re-enrichment keeps the scores"
    );
    RatingsStore::set_ratings(&store, &RatingsTarget::Item(424_242), scores, 1_000)
        .await
        .unwrap();

    // -----------------------------------------------------------------
    // MetadataTranslationStore (ADR-0062, B564): a matched show and episode
    // are gaps until a row for the language exists; a recorded miss closes
    // the gap until it ages past the cutoff; reads return the asked-for
    // language plus the original.
    // -----------------------------------------------------------------
    // A show key fresh per run (as the audio-analysis section does with its
    // id), so an `eng` row a previous run left in a persistent postgres
    // cannot close this run's gap. The episode keeps its fixed id: it never
    // gets an `eng` row.
    let tr_show_key = format!(
        "/media/conformance/Translation Show {}",
        UserId::new().0.simple()
    );
    SeriesMetadataStore::upsert_series_metadata(
        &store,
        SeriesMetadata {
            series_key: tr_show_key.clone(),
            series_name: "Conformance Show".into(),
            match_provider: Some("tvdb".into()),
            match_external_id: Some("76666".into()),
            match_source: Some("search".into()),
            metadata_refreshed_at: Some(1_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    MediaStore::set_item_match(
        &store,
        9_100_001,
        "tvdb",
        "76666",
        "search",
        Some(0.9),
        1_000,
    )
    .await
    .unwrap();
    let gaps = MetadataTranslationStore::translation_gaps(&store, "tvdb", "eng", 0, 100)
        .await
        .unwrap();
    let show_owner = TranslationOwner::Series(tr_show_key.clone());
    let ep_owner = TranslationOwner::Item(9_100_001);
    let show_gap = gaps
        .iter()
        .find(|g| g.owner == show_owner)
        .expect("a matched show with no row is a gap");
    assert_eq!(show_gap.series_external_id, "76666");
    let ep_gap = gaps
        .iter()
        .find(|g| g.owner == ep_owner)
        .expect("a matched episode with no row is a gap");
    assert_eq!((ep_gap.season, ep_gap.episode), (Some(1), Some(1)));
    assert!(
        gaps.iter().position(|g| g.owner == show_owner)
            < gaps.iter().position(|g| g.owner == ep_owner),
        "shows come before episodes"
    );

    let eng = LocalizedText {
        language: "eng".into(),
        title: Some("Silver Rock".into()),
        overview: Some("Goku sets out.".into()),
        is_original: false,
    };
    let jpn = LocalizedText {
        language: "jpn".into(),
        title: Some("ドラゴンボール".into()),
        overview: Some("悟空".into()),
        is_original: true,
    };
    let fra_missing = LocalizedText {
        language: "fra".into(),
        ..Default::default()
    };
    MetadataTranslationStore::upsert_translations(
        &store,
        &show_owner,
        &[eng.clone(), jpn.clone(), fra_missing.clone()],
        2_000,
    )
    .await
    .unwrap();
    MetadataTranslationStore::upsert_translations(
        &store,
        &ep_owner,
        std::slice::from_ref(&fra_missing),
        2_000,
    )
    .await
    .unwrap();
    // Upsert replaces in place.
    let eng2 = LocalizedText {
        overview: Some("Goku sets out again.".into()),
        ..eng.clone()
    };
    MetadataTranslationStore::upsert_translations(
        &store,
        &show_owner,
        std::slice::from_ref(&eng2),
        2_500,
    )
    .await
    .unwrap();

    let gaps = MetadataTranslationStore::translation_gaps(&store, "tvdb", "eng", 0, 100)
        .await
        .unwrap();
    assert!(
        !gaps.iter().any(|g| g.owner == show_owner),
        "eng row closes the show's gap"
    );
    assert!(
        gaps.iter().any(|g| g.owner == ep_owner),
        "episode still has no eng row"
    );
    let fra = MetadataTranslationStore::translation_gaps(&store, "tvdb", "fra", 1_000, 100)
        .await
        .unwrap();
    assert!(
        !fra.iter()
            .any(|g| g.owner == ep_owner || g.owner == show_owner),
        "a recent miss is not asked again"
    );
    let fra = MetadataTranslationStore::translation_gaps(&store, "tvdb", "fra", 3_000, 100)
        .await
        .unwrap();
    assert!(
        fra.iter().any(|g| g.owner == ep_owner),
        "a miss older than the cutoff is asked again"
    );

    let mut rows = MetadataTranslationStore::translations_for(
        &store,
        &[show_owner.clone(), ep_owner.clone()],
        &["eng".to_string()],
        true,
    )
    .await
    .unwrap();
    rows.sort_by(|a, b| a.1.language.cmp(&b.1.language));
    assert_eq!(
        rows,
        vec![(show_owner.clone(), eng2), (show_owner.clone(), jpn)],
        "the asked-for language and the original, nothing else"
    );
    let none = MetadataTranslationStore::translations_for(
        &store,
        &[ep_owner],
        &["deu".to_string()],
        false,
    )
    .await
    .unwrap();
    assert!(none.is_empty());
    // More owners than either engine binds in one query: read in chunks, so
    // a whole-library episode list still finds its rows.
    let mut many: Vec<TranslationOwner> = (0..40_000u64)
        .map(|i| TranslationOwner::Series(format!("absent-{i}")))
        .collect();
    many.push(show_owner.clone());
    let found = MetadataTranslationStore::translations_for(&store, &many, &[], true)
        .await
        .unwrap();
    assert_eq!(found.len(), 1, "40k owners: {found:?}");
    assert_eq!(found[0].0, show_owner);

    // -----------------------------------------------------------------
    // SortKey::ParentalRating: the CASE ranking must order identically on
    // both engines — known ratings by maturity (case and surrounding spaces
    // ignored), unknown / empty / NULL lowest, ties by id.
    // -----------------------------------------------------------------
    let rating_rows: [(MediaId, Option<&str>); 8] = [
        (9601, Some("NC-17")),
        (9602, Some(" pg-13 ")),
        (9603, Some("tv-ma")),
        (9604, Some("G")),
        (9605, Some("Not Rated")),
        (9606, Some("")),
        (9607, None),
        (9608, Some("PG-13\n")),
    ];
    for (id, rating) in rating_rows {
        let mut item = media_item(id, &format!("Rating {id}"));
        item.metadata.official_rating = rating.map(str::to_string);
        MediaStore::put(&store, item).await.unwrap();
    }
    for (dir, expected) in [
        (
            pharos_core::SortDir::Asc,
            [9605, 9606, 9607, 9608, 9604, 9602, 9603, 9601],
        ),
        (
            pharos_core::SortDir::Desc,
            [9601, 9603, 9602, 9604, 9605, 9606, 9607, 9608],
        ),
    ] {
        let (items, _) = MediaStore::query(
            &store,
            &MediaQuery {
                sort: vec![(pharos_core::SortKey::ParentalRating, dir)],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let got: Vec<MediaId> = items
            .iter()
            .map(|i| i.id)
            .filter(|id| (9601..=9608).contains(id))
            .collect();
        assert_eq!(got, expected, "ParentalRating {dir:?} order");
    }

    // -----------------------------------------------------------------
    // Tag policy scope (B266): `BlockedTags` hides an item carrying any of
    // them, `AllowedTags` shows only items carrying one; names match without
    // regard to case.
    // -----------------------------------------------------------------
    for (id, tags) in [
        (9701 as MediaId, vec!["Gore"]),
        (9702, vec!["family"]),
        (9703, vec![]),
        (9704, vec!["Family", "gore"]),
    ] {
        MediaStore::put(&store, media_item(id, &format!("Tagged {id}")))
            .await
            .unwrap();
        let tags: Vec<String> = tags.into_iter().map(String::from).collect();
        TagStore::link_item_tags(&store, id, &tags).await.unwrap();
    }
    for (blocked, allowed, expected) in [
        (vec!["GORE"], vec![], vec![9702, 9703]),
        (vec![], vec!["FAMILY"], vec![9702, 9704]),
        (vec!["gore"], vec!["family"], vec![9702]),
    ] {
        let scope = pharos_core::TagScope {
            blocked_lc: blocked.iter().map(|t| t.to_lowercase()).collect(),
            allowed_lc: allowed.iter().map(|t| t.to_lowercase()).collect(),
        };
        let scoped = MediaQuery {
            tag_scope: Some(scope.clone()),
            ..Default::default()
        };
        let (items, _) = MediaStore::query(&store, &scoped).await.unwrap();
        // query_ids answers the same ids in the same order, paged or not.
        // Pinned to this block's ids: other tests write rows into the shared
        // postgres database while this runs.
        let own = MediaQuery {
            filters: pharos_core::MediaFilters {
                ids: (9701..=9704).collect(),
                ids_present: true,
                ..Default::default()
            },
            ..scoped.clone()
        };
        let paged = MediaQuery {
            start_index: 1,
            limit: Some(2),
            ..own.clone()
        };
        let (whole, _) = MediaStore::query(&store, &own).await.unwrap();
        let (page, _) = MediaStore::query(&store, &paged).await.unwrap();
        for (q, rows) in [(&own, &whole), (&paged, &page)] {
            assert_eq!(
                MediaStore::query_ids(&store, q).await.unwrap(),
                rows.iter().map(|i| i.id).collect::<Vec<_>>(),
                "query_ids {scope:?}"
            );
            let (shallow, shallow_total) = MediaStore::query_shallow(&store, q).await.unwrap();
            let (_, total) = MediaStore::query(&store, q).await.unwrap();
            assert_eq!(shallow_total, total, "query_shallow total {scope:?}");
            assert_eq!(
                shallow,
                rows.iter().cloned().map(shallow_of).collect::<Vec<_>>(),
                "query_shallow {scope:?}"
            );
        }
        let mut got: Vec<MediaId> = items
            .iter()
            .map(|i| i.id)
            .filter(|id| (9701..=9704).contains(id))
            .collect();
        got.sort_unstable();
        assert_eq!(got, expected, "{scope:?}");
    }

    // -----------------------------------------------------------------
    // MediaSegmentStore (T86 / B123). The scan stamp is what separates
    // "analysed, found nothing" from "never analysed", and it had no
    // conformance coverage at all — its Postgres placeholders were only
    // ever type-checked, never executed.
    // -----------------------------------------------------------------
    let seg_item: MediaId = 951;
    assert_eq!(
        MediaSegmentStore::segment_scan_version(&store, seg_item)
            .await
            .unwrap(),
        None
    );
    MediaSegmentStore::set_media_segments(
        &store,
        seg_item,
        &[DetectedSegment {
            kind: MediaSegmentKind::Intro,
            start_ms: 12_000,
            end_ms: 32_000,
            detector: "chromaprint".into(),
            confidence: 0.75,
        }],
        SEGMENT_SCHEMA_VERSION,
    )
    .await
    .unwrap();
    MediaSegmentStore::set_segment_scan(&store, seg_item, SEGMENT_SCHEMA_VERSION)
        .await
        .unwrap();
    let segs = MediaSegmentStore::media_segments_for(&store, seg_item)
        .await
        .unwrap();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].start_ms, 12_000);
    assert_eq!(
        MediaSegmentStore::segment_scan_version(&store, seg_item)
            .await
            .unwrap(),
        Some(SEGMENT_SCHEMA_VERSION)
    );
    // Re-stamping the same item UPDATES rather than duplicating (the primary
    // key is the item), so a later algorithm version supersedes the old one.
    MediaSegmentStore::set_segment_scan(&store, seg_item, SEGMENT_SCHEMA_VERSION + 7)
        .await
        .unwrap();
    assert_eq!(
        MediaSegmentStore::segment_scan_version(&store, seg_item)
            .await
            .unwrap(),
        Some(SEGMENT_SCHEMA_VERSION + 7)
    );

    // B289 — the stored editions read back on their own, and `scan_state`
    // reports whether a row has any so the scanner can skip the read.
    let with_editions: MediaId = 7000;
    let without_editions: MediaId = 7001;
    let editions = vec![pharos_core::AlternateMediaSource {
        id: "3d".into(),
        path: "/media/conformance-editions/Film - 3D.mkv".into(),
        size_bytes: Some(4242),
        ..Default::default()
    }];
    for (id, alts) in [
        (with_editions, editions.clone()),
        (without_editions, Vec::new()),
    ] {
        let mut it = media_item(id, "Editions");
        it.path = format!("/media/conformance-editions/{id}.mkv").into();
        it.probe.alternate_sources = alts;
        MediaStore::put(&store, it).await.unwrap();
    }
    let edition_scan =
        MediaStore::begin_scan(&store, std::path::Path::new("/media/conformance-editions"))
            .await
            .unwrap();
    MediaStore::mark_seen_batch(
        &store,
        &[
            (with_editions, 1_700_000_300, 1),
            (without_editions, 1_700_000_300, 1),
        ],
        edition_scan,
    )
    .await
    .unwrap();
    assert_eq!(
        MediaStore::alternate_sources(&store, with_editions)
            .await
            .unwrap(),
        editions,
        "a row with editions returns them"
    );
    assert!(
        MediaStore::alternate_sources(&store, without_editions)
            .await
            .unwrap()
            .is_empty(),
        "a row without editions returns none"
    );
    assert!(
        MediaStore::alternate_sources(&store, 7999)
            .await
            .unwrap()
            .is_empty(),
        "an absent row returns none"
    );
    let with_state = MediaStore::scan_state(&store, with_editions)
        .await
        .unwrap()
        .unwrap();
    assert!(
        with_state.has_editions,
        "scan_state flags a row with editions"
    );
    let without_state = MediaStore::scan_state(&store, without_editions)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !without_state.has_editions,
        "scan_state does not flag a row without editions"
    );

    // -----------------------------------------------------------------
    // Spec 024 / V385 — audio analysis: written by `put_audio_analysis` only,
    // kept across a re-`put`, valid only while the file signature matches.
    // -----------------------------------------------------------------
    // A fresh id per run (as section 10b does with its tag), so a second run
    // against a persistent postgres does not find last run's analysis. The
    // shift keeps it, and `song + 1`, inside i64.
    let song: MediaId = (UserId::new().0.as_u128() as u64) >> 2;
    let mut item = media_item(song, "song");
    item.kind = MediaKind::Audio;
    item.path = format!("/media/conformance/song-{song}.flac").into();
    MediaStore::put(&store, item.clone()).await.unwrap();
    assert_eq!(
        MediaStore::get(&store, song)
            .await
            .unwrap()
            .probe
            .audio_analysis,
        None,
        "a new song is unanalysed"
    );
    let analysis = pharos_core::AudioAnalysis::from_readings(
        Some((128.5, pharos_core::TempoSource::Tag)),
        Some(0.72),
        1,
    );
    MediaStore::put_audio_analysis(&store, song, analysis, (1_700_000_000, 4_096))
        .await
        .unwrap();
    let got = MediaStore::get(&store, song).await.unwrap().probe;
    assert_eq!(got.audio_analysis, Some(analysis));
    assert_eq!(got.bpm(), Some(128.5));
    assert_eq!(got.tempo_source(), Some(pharos_core::TempoSource::Tag));
    assert_eq!(got.energy(), Some(0.72));
    // The list path decodes the same columns.
    let listed = MediaStore::list(&store).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|i| i.id == song)
            .unwrap()
            .probe
            .audio_analysis,
        Some(analysis)
    );

    // A re-probe `put` carrying no analysis keeps the stored one.
    MediaStore::put(&store, item.clone()).await.unwrap();
    assert_eq!(
        MediaStore::get(&store, song)
            .await
            .unwrap()
            .probe
            .audio_analysis,
        Some(analysis),
        "put never writes the analysis columns"
    );

    // The scan stamps the signature the analysis read: still valid.
    let scan = MediaStore::begin_scan(&store, std::path::Path::new("/media/conformance"))
        .await
        .unwrap();
    MediaStore::mark_seen(&store, song, scan, 1_700_000_000, 4_096)
        .await
        .unwrap();
    assert_eq!(
        MediaStore::get(&store, song)
            .await
            .unwrap()
            .probe
            .audio_analysis,
        Some(analysis)
    );
    // The file changes: the analysis no longer applies.
    MediaStore::mark_seen(&store, song, scan, 1_700_000_060, 4_096)
        .await
        .unwrap();
    assert_eq!(
        MediaStore::get(&store, song)
            .await
            .unwrap()
            .probe
            .audio_analysis,
        None,
        "a changed file reads as unanalysed"
    );

    // "Found nothing" is stored, so the song is not decoded again.
    let nothing = pharos_core::AudioAnalysis {
        version: 1,
        ..Default::default()
    };
    MediaStore::put_audio_analysis(&store, song, nothing, (1_700_000_060, 4_096))
        .await
        .unwrap();
    assert_eq!(
        MediaStore::get(&store, song)
            .await
            .unwrap()
            .probe
            .audio_analysis,
        Some(nothing)
    );
    // An absent row is a no-op.
    MediaStore::put_audio_analysis(&store, song + 1, analysis, (1, 1))
        .await
        .unwrap();

    // -----------------------------------------------------------------
    // Picture check (black bars): written by `put_picture_check` only, kept
    // across a re-`put`, valid only while the file signature matches.
    // -----------------------------------------------------------------
    let episode: MediaId = (UserId::new().0.as_u128() as u64) >> 2;
    let mut item = media_item(episode, "bars");
    item.path = format!("/media/conformance/bars-{episode}.mkv").into();
    MediaStore::put(&store, item.clone()).await.unwrap();
    assert_eq!(
        MediaStore::get(&store, episode)
            .await
            .unwrap()
            .probe
            .picture_check,
        None,
        "new file is unchecked"
    );
    let bars = pharos_core::PictureCheck {
        version: 1,
        area: Some(pharos_core::PictureArea {
            x: 242,
            y: 0,
            width: 1436,
            height: 1080,
        }),
    };
    MediaStore::put_picture_check(&store, episode, bars, (1_700_000_000, 4_096))
        .await
        .unwrap();
    let got = MediaStore::get(&store, episode).await.unwrap().probe;
    assert_eq!(got.picture_check, Some(bars));
    assert_eq!(got.picture_area(), bars.area);
    let listed = MediaStore::list(&store).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|i| i.id == episode)
            .unwrap()
            .probe
            .picture_check,
        Some(bars),
        "the list path decodes the same columns"
    );
    MediaStore::put(&store, item.clone()).await.unwrap();
    assert_eq!(
        MediaStore::get(&store, episode)
            .await
            .unwrap()
            .probe
            .picture_check,
        Some(bars),
        "put never writes the picture columns"
    );
    let scan = MediaStore::begin_scan(&store, std::path::Path::new("/media/conformance"))
        .await
        .unwrap();
    MediaStore::mark_seen(&store, episode, scan, 1_700_000_000, 4_096)
        .await
        .unwrap();
    assert_eq!(
        MediaStore::get(&store, episode)
            .await
            .unwrap()
            .probe
            .picture_check,
        Some(bars)
    );
    MediaStore::mark_seen(&store, episode, scan, 1_700_000_060, 4_096)
        .await
        .unwrap();
    assert_eq!(
        MediaStore::get(&store, episode)
            .await
            .unwrap()
            .probe
            .picture_check,
        None,
        "a changed file reads as unchecked"
    );
    let no_bars = pharos_core::PictureCheck {
        version: 1,
        area: None,
    };
    MediaStore::put_picture_check(&store, episode, no_bars, (1_700_000_060, 4_096))
        .await
        .unwrap();
    let got = MediaStore::get(&store, episode).await.unwrap().probe;
    assert_eq!(got.picture_check, Some(no_bars), "no bars is stored too");
    assert_eq!(got.picture_area(), None);
    MediaStore::put_picture_check(&store, episode + 1, bars, (1, 1))
        .await
        .unwrap();

    // -----------------------------------------------------------------
    // Spec 028 — subtitle styling: one row per item, replaced by a new
    // source choice, plan_json left out of the index, gone with the item.
    // Last, because the cascade check sweeps the whole conformance root.
    // -----------------------------------------------------------------
    let film: MediaId = (UserId::new().0.as_u128() as u64) >> 2;
    MediaStore::put(&store, media_item(film, "styled"))
        .await
        .unwrap();
    assert_eq!(
        SubtitleStylingStore::subtitle_styling(&store, film)
            .await
            .unwrap(),
        None
    );
    let styled = SubtitleStyling {
        item_id: film,
        source_index: 2,
        source_mtime: 1_700_000_000,
        source_size: u64::from(u32::MAX) + 7,
        sidecar_mtime: Some(1_700_000_001),
        sidecar_size: Some(321),
        director_version: 1,
        outcome: "styled".into(),
        plan_json: Some(r#"{"effects":[]}"#.into()),
        styled_at: 1_700_000_100,
    };
    SubtitleStylingStore::put_subtitle_styling(&store, styled.clone())
        .await
        .unwrap();
    assert_eq!(
        SubtitleStylingStore::subtitle_styling(&store, film)
            .await
            .unwrap(),
        Some(styled.clone())
    );
    let index = SubtitleStylingStore::subtitle_styling_index(&store)
        .await
        .unwrap();
    let indexed = index.iter().find(|r| r.item_id == film).unwrap();
    assert_eq!(indexed.plan_json, None, "the index never loads plans");
    assert_eq!(
        SubtitleStyling {
            plan_json: None,
            ..styled.clone()
        },
        *indexed
    );
    // Same key: an upsert.
    let redone = SubtitleStyling {
        director_version: 2,
        styled_at: 1_700_000_200,
        ..styled.clone()
    };
    SubtitleStylingStore::put_subtitle_styling(&store, redone.clone())
        .await
        .unwrap();
    assert_eq!(
        SubtitleStylingStore::subtitle_styling(&store, film)
            .await
            .unwrap(),
        Some(redone)
    );
    // A new source replaces the old row; a version-only row has no plan or sidecar.
    let version_only = SubtitleStyling {
        source_index: 5,
        sidecar_mtime: None,
        sidecar_size: None,
        outcome: "undecodable".into(),
        plan_json: None,
        ..styled
    };
    SubtitleStylingStore::put_subtitle_styling(&store, version_only.clone())
        .await
        .unwrap();
    assert_eq!(
        SubtitleStylingStore::subtitle_styling(&store, film)
            .await
            .unwrap(),
        Some(version_only)
    );
    let index = SubtitleStylingStore::subtitle_styling_index(&store)
        .await
        .unwrap();
    assert_eq!(index.iter().filter(|r| r.item_id == film).count(), 1);
    // B1202: the stored signal pass, one per item, upserted, gone with it.
    assert_eq!(
        SubtitleStylingStore::subtitle_signals(&store, film)
            .await
            .unwrap(),
        None
    );
    let measured = pharos_core::SubtitleSignalsRow {
        item_id: film,
        source_mtime: 1_700_000_000,
        source_size: u64::from(u32::MAX) + 7,
        audio_stream: Some(1),
        signals_version: 1,
        signals_json: r#"{"windows":[]}"#.into(),
        measured_at: 1_700_000_300,
    };
    SubtitleStylingStore::put_subtitle_signals(&store, measured.clone())
        .await
        .unwrap();
    let remeasured = pharos_core::SubtitleSignalsRow {
        audio_stream: None,
        signals_version: 2,
        measured_at: 1_700_000_400,
        ..measured
    };
    SubtitleStylingStore::put_subtitle_signals(&store, remeasured.clone())
        .await
        .unwrap();
    assert_eq!(
        SubtitleStylingStore::subtitle_signals(&store, film)
            .await
            .unwrap(),
        Some(remeasured)
    );
    // Spec 040: subtitle checks, one row per track source, upserted, scores
    // left out of the index, gone with the item.
    assert!(SubtitleCheckStore::subtitle_checks(&store, film)
        .await
        .unwrap()
        .is_empty());
    let pending = pharos_core::SubtitleCheckRow {
        item_id: film,
        source_key: "stream:3".into(),
        source_mtime: 1_700_000_000,
        source_size: u64::from(u32::MAX) + 7,
        sidecar_mtime: None,
        sidecar_size: None,
        check_version: 1,
        verdict: None,
        reason: "aligner timed out".into(),
        offset_ms: None,
        ratio: None,
        scores_json: None,
        attempts: 1,
        retry_at: Some(1_700_003_600),
        checked_at: 1_700_000_000,
        pieces_json: None,
    };
    let checked = pharos_core::SubtitleCheckRow {
        verdict: Some("retimed".into()),
        reason: "median=0.90 decoy=0.25 hits=11/12 offset_ms=-1500 ratio=1.042709".into(),
        offset_ms: Some(-1_500),
        ratio: Some(25.0 / 23.976),
        scores_json: Some(r#"{"stages":[]}"#.into()),
        attempts: 0,
        retry_at: None,
        checked_at: 1_700_004_000,
        ..pending.clone()
    };
    // FR-026: a piecewise correction survives the round trip and the index.
    let pieces = pharos_core::SubtitleCheckRow {
        source_key: "sidecar:0abc".into(),
        sidecar_mtime: Some(1_700_000_003),
        sidecar_size: Some(4_096),
        verdict: Some("retimed".into()),
        reason: "pieces=2 ref=track:2".into(),
        ratio: Some(1.0),
        pieces_json: Some(
            r#"[{"from_ms":0,"offset_ms":2000},{"from_ms":62100,"offset_ms":92400}]"#.into(),
        ),
        attempts: 0,
        retry_at: None,
        ..pending.clone()
    };
    let sidecar = pharos_core::SubtitleCheckRow {
        source_key: "sidecar:00ff".into(),
        sidecar_mtime: Some(1_700_000_002),
        sidecar_size: Some(2_048),
        verdict: Some("unknown".into()),
        reason: "too_few_lines:3".into(),
        attempts: 0,
        retry_at: None,
        ..pending.clone()
    };
    for row in [pending, checked.clone(), sidecar.clone(), pieces.clone()] {
        SubtitleCheckStore::put_subtitle_check(&store, row)
            .await
            .unwrap();
    }
    assert_eq!(
        SubtitleCheckStore::subtitle_checks(&store, film)
            .await
            .unwrap(),
        vec![sidecar.clone(), pieces.clone(), checked.clone()]
    );
    let index: Vec<_> = SubtitleCheckStore::subtitle_check_index(&store)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.item_id == film)
        .collect();
    assert_eq!(
        index,
        vec![
            sidecar,
            pieces,
            pharos_core::SubtitleCheckRow {
                scores_json: None,
                ..checked
            }
        ]
    );
    // Deleting the item cascades.
    let sweep = MediaStore::begin_scan(&store, std::path::Path::new("/media/conformance"))
        .await
        .unwrap();
    let swept = MediaStore::sweep_unseen(&store, sweep, "/media/conformance")
        .await
        .unwrap();
    assert!(swept.contains(&film));
    assert_eq!(
        SubtitleStylingStore::subtitle_styling(&store, film)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        SubtitleStylingStore::subtitle_signals(&store, film)
            .await
            .unwrap(),
        None
    );
    assert!(SubtitleCheckStore::subtitle_checks(&store, film)
        .await
        .unwrap()
        .is_empty());
}

/// Spec 033 — the series split's store contract: a put keeps a key the
/// split wrote, the split's writes land, overrides are kept once, and the
/// match pass sees a split folder as two shows.
async fn run_series_identity_conformance<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::SeriesMetadataStore
        + pharos_core::SeriesIdentityStore
        + pharos_core::MetadataTranslationStore
        + Send
        + Sync,
{
    use pharos_core::{OverrideSource, SeriesKeyUpdate, SeriesOverride};
    const ROOT: &str = "/media/series-identity";
    const FOLDER: &str = "/media/series-identity/Show A";
    let split = format!("{FOLDER}\u{1f}1971");
    let ep = |id: u64, file: &str, year: Option<u32>| {
        let mut item = media_item(MediaId::from(id), file);
        item.path = format!("{FOLDER}/Season 1/{file}").into();
        item.kind = MediaKind::Episode;
        item.series = Some(SeriesInfo {
            series_name: "Show A".into(),
            season_number: Some(1),
            episode_number: Some(1),
            series_folder: Some(FOLDER.into()),
            series_year: year,
            series_key: None,
        });
        item
    };
    let old = ep(9_300_001, "Show A (1971) - S01E01.mkv", None);
    let new = ep(9_300_002, "Show A (1996) - S01E01.mkv", None);
    MediaStore::put(&store, old.clone()).await.unwrap();
    MediaStore::put(&store, new.clone()).await.unwrap();

    let mut rows = store.series_identity_rows(ROOT).await.unwrap();
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|r| r.series_key.is_none() && r.series_year.is_none()));
    assert!(store
        .series_identity_rows("/media/elsewhere")
        .await
        .unwrap()
        .is_empty());

    let updates = [
        SeriesKeyUpdate {
            path: rows[0].path.clone(),
            series_key: Some(split.clone()),
            series_year: Some(1971),
        },
        SeriesKeyUpdate {
            path: rows[1].path.clone(),
            series_key: None,
            series_year: Some(1996),
        },
    ];
    assert_eq!(store.set_series_keys(&updates).await.unwrap(), 2);
    assert_eq!(
        store.set_series_keys(&updates).await.unwrap(),
        0,
        "idempotent"
    );

    // A re-probe writes no key and the folder's (absent) year; the split's
    // key and stated year stay.
    MediaStore::put(&store, old.clone()).await.unwrap();
    MediaStore::put_batch(&store, std::slice::from_ref(&new))
        .await
        .unwrap();
    let got = MediaStore::get(&store, old.id).await.unwrap();
    let series = got.series.unwrap();
    assert_eq!(series.series_key.as_deref(), Some(split.as_str()));
    assert_eq!(series.series_year, Some(1971));
    let got = MediaStore::get(&store, new.id).await.unwrap();
    assert_eq!(got.series.unwrap().series_year, Some(1996));

    // A moved file (new folder) loses the old folder's split.
    let mut moved = old.clone();
    if let Some(s) = moved.series.as_mut() {
        s.series_folder = Some(format!("{ROOT}/Show A (1971)"));
        s.series_year = Some(1971);
    }
    MediaStore::put(&store, moved).await.unwrap();
    let got = MediaStore::get(&store, old.id).await.unwrap();
    assert_eq!(got.series.unwrap().series_key, None);
    MediaStore::put(&store, old.clone()).await.unwrap();
    store.set_series_keys(&[updates[0].clone()]).await.unwrap();

    // The match pass sees two shows, each with its own year.
    let need = SeriesMetadataStore::series_needing_match(&store, 1000, i64::MAX)
        .await
        .unwrap();
    let year_of = |key: &str| {
        need.iter()
            .find(|c| c.series_key == key)
            .map(|c| c.series_year)
    };
    assert_eq!(year_of(FOLDER), Some(Some(1996)));
    assert_eq!(year_of(&split), Some(Some(1971)));

    // Overrides: one owner row per folder and source.
    let owner = SeriesOverride {
        id: 0,
        series_folder: FOLDER.into(),
        path: None,
        target_key: FOLDER.into(),
        target_name: None,
        target_year: Some(1996),
        source: OverrideSource::Scanner,
        created_by: None,
        created_at: 1_700_000_000,
    };
    assert!(store.insert_series_override(owner.clone()).await.unwrap());
    assert!(!store
        .insert_series_override(SeriesOverride {
            target_year: Some(1971),
            ..owner.clone()
        })
        .await
        .unwrap());
    assert!(store
        .insert_series_override(SeriesOverride {
            source: OverrideSource::Admin,
            created_by: Some("admin".into()),
            ..owner.clone()
        })
        .await
        .unwrap());
    let all = store.series_overrides(&[FOLDER.to_string()]).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].target_year, Some(1996));
    assert_eq!(all[0].source, OverrideSource::Scanner);
    assert_eq!(all[1].source, OverrideSource::Admin);
    assert!(store.series_overrides(&[]).await.unwrap().is_empty());

    // The stored match's premiere year, by key.
    SeriesMetadataStore::upsert_series_metadata(
        &store,
        pharos_core::SeriesMetadata {
            series_key: FOLDER.into(),
            series_name: "Show A".into(),
            match_source: Some("search".into()),
            // 1996-10-07T00:00:00Z
            premiere_date: Some(844_646_400),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let years = store
        .series_premiere_years(&[FOLDER.to_string(), split.clone()])
        .await
        .unwrap();
    assert_eq!(years.get(FOLDER), Some(&1996));
    assert_eq!(years.get(&split), None);

    // V892 — an episode waits for its show: eligible only once the show (by
    // its identity key) has a match row.
    let waiting = |items: &[MediaItem]| items.iter().any(|i| i.id == old.id);
    let need = MediaStore::items_needing_match(&store, 1000, i64::MAX)
        .await
        .unwrap();
    assert!(!waiting(&need), "the split 1971 group has no match row yet");
    assert!(
        need.iter().any(|i| i.id == new.id),
        "the folder's show is matched"
    );
    SeriesMetadataStore::upsert_series_metadata(
        &store,
        pharos_core::SeriesMetadata {
            series_key: split.clone(),
            series_name: "Show A".into(),
            match_source: Some("none".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let need = MediaStore::items_needing_match(&store, 1000, i64::MAX)
        .await
        .unwrap();
    assert!(waiting(&need));

    // V891 — a show's episodes by identity key, the local side of episode fit.
    let eps = store.series_episodes(&split).await.unwrap();
    assert_eq!(
        eps,
        vec![pharos_core::SeriesEpisodeRow {
            id: old.id,
            path: old.path.to_string_lossy().into_owned(),
            title: old.title.clone(),
            season: Some(1),
            episode: Some(1),
            premiere_date: None,
            match_source: None,
            match_provider: None,
            match_external_id: None,
        }]
    );
    let eps = store.series_episodes(FOLDER).await.unwrap();
    assert_eq!(eps.len(), 1);
    assert_eq!(eps[0].path, new.path.to_string_lossy());
    assert!(store.series_episodes("/nowhere").await.unwrap().is_empty());

    // V891 — a flagged match round-trips, and the next upsert clears it.
    let flagged = pharos_core::SeriesMetadata {
        series_key: FOLDER.into(),
        series_name: "Show A".into(),
        match_source: Some("search".into()),
        match_flag: Some("ambiguous".into()),
        match_runner_up_id: Some("900004".into()),
        match_runner_up_score: Some(0.25),
        ..Default::default()
    };
    SeriesMetadataStore::upsert_series_metadata(&store, flagged.clone())
        .await
        .unwrap();
    let by_key = |m: std::collections::HashMap<String, pharos_core::SeriesMetadata>| {
        m.get(FOLDER).cloned().unwrap()
    };
    let got = by_key(
        SeriesMetadataStore::series_metadata_by_keys(&store, &[FOLDER.to_string()])
            .await
            .unwrap(),
    );
    assert_eq!(got.match_flag.as_deref(), Some("ambiguous"));
    assert_eq!(got.match_runner_up_id.as_deref(), Some("900004"));
    assert_eq!(got.match_runner_up_score, Some(0.25));
    let keys = [FOLDER.to_string(), split.clone()];
    assert_eq!(
        store.ambiguous_series(&keys).await.unwrap(),
        std::collections::HashSet::from([FOLDER.to_string()])
    );
    assert!(store.ambiguous_series(&[]).await.unwrap().is_empty());
    SeriesMetadataStore::upsert_series_metadata(
        &store,
        pharos_core::SeriesMetadata {
            match_flag: None,
            match_runner_up_id: None,
            match_runner_up_score: None,
            ..flagged
        },
    )
    .await
    .unwrap();
    let got = by_key(
        SeriesMetadataStore::series_metadata_by_keys(&store, &[FOLDER.to_string()])
            .await
            .unwrap(),
    );
    assert_eq!(
        (
            got.match_flag,
            got.match_runner_up_id,
            got.match_runner_up_score
        ),
        (None, None, None)
    );
    assert!(store.ambiguous_series(&keys).await.unwrap().is_empty());

    // V940 — episode reconciliation marks, re-admission, and translation deletion.
    assert_eq!(store.mark_series_reconcile(&split, 100).await.unwrap(), 1);
    assert_eq!(
        store.series_reconcile_pending(10).await.unwrap(),
        vec![(old.id, 100)]
    );
    MediaStore::put(&store, old.clone()).await.unwrap();
    assert_eq!(
        store.series_reconcile_pending(10).await.unwrap(),
        vec![(old.id, 100)]
    );
    assert!(!store.clear_series_reconcile(old.id, 99).await.unwrap());
    assert_eq!(
        store.series_reconcile_pending(10).await.unwrap(),
        vec![(old.id, 100)]
    );
    assert!(store.clear_series_reconcile(old.id, 100).await.unwrap());
    assert!(store.series_reconcile_pending(10).await.unwrap().is_empty());

    assert_eq!(store.mark_reconcile_items(&[], 200).await.unwrap(), 0);
    assert_eq!(store.mark_reconcile_items(&[new.id], 200).await.unwrap(), 1);
    assert_eq!(
        store.series_reconcile_pending(10).await.unwrap(),
        vec![(new.id, 200)]
    );
    assert!(store.clear_series_reconcile(new.id, 200).await.unwrap());
    MediaStore::set_item_match(&store, new.id, "tvdb", "900005", "manual", None, 300)
        .await
        .unwrap();
    assert_eq!(store.mark_reconcile_items(&[new.id], 400).await.unwrap(), 0);
    assert!(store.series_reconcile_pending(10).await.unwrap().is_empty());
    let by_path = [
        old.path.to_string_lossy().into_owned(),
        new.path.to_string_lossy().into_owned(),
        "/tv/nowhere.mkv".to_string(),
    ];
    assert_eq!(store.mark_reconcile_paths(&[], 450).await.unwrap(), 0);
    assert_eq!(store.mark_reconcile_paths(&by_path, 500).await.unwrap(), 1);
    assert_eq!(
        store.series_reconcile_pending(10).await.unwrap(),
        vec![(old.id, 500)]
    );
    assert!(store.clear_series_reconcile(old.id, 500).await.unwrap());

    MediaStore::set_artwork(&store, old.id, "Primary", "tvdb", "/cache/old-still.jpg")
        .await
        .unwrap();
    MediaStore::set_artwork(&store, old.id, "Thumb", "local", "/tv/x-thumb.jpg")
        .await
        .unwrap();
    assert_eq!(
        store.delete_provider_artwork(old.id).await.unwrap(),
        vec![("Primary".to_string(), "/cache/old-still.jpg".to_string())]
    );
    assert_eq!(
        MediaStore::artwork_for(&store, old.id).await.unwrap(),
        vec![(
            "Thumb".to_string(),
            "local".to_string(),
            "/tv/x-thumb.jpg".to_string()
        )]
    );

    assert_eq!(store.readmit_series(&[]).await.unwrap(), 0);
    assert_eq!(
        store.readmit_series(&[FOLDER.to_string()]).await.unwrap(),
        1
    );

    let owner = TranslationOwner::Item(old.id);
    MetadataTranslationStore::upsert_translations(
        &store,
        &owner,
        &[LocalizedText {
            language: "eng".into(),
            title: Some("x".into()),
            ..Default::default()
        }],
        1,
    )
    .await
    .unwrap();
    assert_eq!(
        MetadataTranslationStore::delete_translations(&store, &owner)
            .await
            .unwrap(),
        1
    );
    assert!(MetadataTranslationStore::translations_for(
        &store,
        std::slice::from_ref(&owner),
        &["eng".to_string()],
        true,
    )
    .await
    .unwrap()
    .is_empty());

    const SHOW_A: &str = "/tv/Show A";
    const SHOW_A_EP: &str = "/tv/Show A/S01E01.mkv";
    const SHOW_B: &str = "/tv/Show B";
    assert!(store
        .insert_series_override(SeriesOverride {
            id: 0,
            series_folder: SHOW_A.into(),
            path: None,
            target_key: SHOW_A.into(),
            target_name: Some("Show A".into()),
            target_year: Some(2005),
            source: OverrideSource::Scanner,
            created_by: None,
            created_at: 1_700_000_010,
        })
        .await
        .unwrap());
    let first_folder_admin = store
        .replace_admin_override(SeriesOverride {
            id: 0,
            series_folder: SHOW_A.into(),
            path: None,
            target_key: format!("{SHOW_A}\u{1f}2005"),
            target_name: Some("Show A (2005)".into()),
            target_year: Some(2005),
            source: OverrideSource::Scanner,
            created_by: Some("alice".into()),
            created_at: 1_700_000_020,
        })
        .await
        .unwrap();
    let second_folder_admin = store
        .replace_admin_override(SeriesOverride {
            id: 999,
            series_folder: SHOW_A.into(),
            path: None,
            target_key: format!("{SHOW_A}\u{1f}2020"),
            target_name: Some("Show A (2020)".into()),
            target_year: Some(2020),
            source: OverrideSource::Scanner,
            created_by: Some("bob".into()),
            created_at: 1_700_000_030,
        })
        .await
        .unwrap();
    assert_ne!(first_folder_admin, second_folder_admin);

    let all_overrides = store.all_series_overrides().await.unwrap();
    let show_a_folder_admin: Vec<&SeriesOverride> = all_overrides
        .iter()
        .filter(|o| {
            o.series_folder == SHOW_A && o.path.is_none() && o.source == OverrideSource::Admin
        })
        .collect();
    assert_eq!(show_a_folder_admin.len(), 1);
    assert_eq!(show_a_folder_admin[0].id, second_folder_admin);
    assert_eq!(
        show_a_folder_admin[0].target_key,
        format!("{SHOW_A}\u{1f}2020")
    );
    assert!(all_overrides.iter().any(|o| {
        o.series_folder == SHOW_A && o.path.is_none() && o.source == OverrideSource::Scanner
    }));

    store
        .replace_admin_override(SeriesOverride {
            id: 0,
            series_folder: SHOW_A.into(),
            path: Some(SHOW_A_EP.into()),
            target_key: format!("{SHOW_A}\u{1f}2005"),
            target_name: None,
            target_year: Some(2005),
            source: OverrideSource::Admin,
            created_by: Some("alice".into()),
            created_at: 1_700_000_040,
        })
        .await
        .unwrap();
    let path_admin_id = store
        .replace_admin_override(SeriesOverride {
            id: 0,
            series_folder: SHOW_A.into(),
            path: Some(SHOW_A_EP.into()),
            target_key: format!("{SHOW_A}\u{1f}2020"),
            target_name: None,
            target_year: Some(2020),
            source: OverrideSource::Admin,
            created_by: Some("bob".into()),
            created_at: 1_700_000_050,
        })
        .await
        .unwrap();

    let all_overrides = store.all_series_overrides().await.unwrap();
    let show_a_path_admin: Vec<&SeriesOverride> = all_overrides
        .iter()
        .filter(|o| {
            o.series_folder == SHOW_A
                && o.path.as_deref() == Some(SHOW_A_EP)
                && o.source == OverrideSource::Admin
        })
        .collect();
    assert_eq!(show_a_path_admin.len(), 1);
    assert_eq!(show_a_path_admin[0].id, path_admin_id);
    assert_eq!(
        show_a_path_admin[0].target_key,
        format!("{SHOW_A}\u{1f}2020")
    );
    assert!(all_overrides
        .windows(2)
        .all(|w| (w[0].created_at, w[0].id) >= (w[1].created_at, w[1].id)));
    let show_a_times: Vec<i64> = all_overrides
        .iter()
        .filter(|o| o.series_folder == SHOW_A)
        .map(|o| o.created_at)
        .collect();
    assert_eq!(
        show_a_times,
        vec![1_700_000_050, 1_700_000_030, 1_700_000_010]
    );

    let deleted = store
        .delete_series_override(path_admin_id)
        .await
        .unwrap()
        .expect("path override exists");
    assert_eq!(deleted.id, path_admin_id);
    assert_eq!(deleted.path.as_deref(), Some(SHOW_A_EP));
    assert_eq!(
        store.delete_series_override(path_admin_id).await.unwrap(),
        None
    );
    assert!(store
        .all_series_overrides()
        .await
        .unwrap()
        .iter()
        .all(|o| o.id != path_admin_id));

    SeriesMetadataStore::upsert_series_metadata(
        &store,
        pharos_core::SeriesMetadata {
            series_key: SHOW_A.into(),
            series_name: "Show A".into(),
            match_source: Some("search".into()),
            match_flag: Some("ambiguous".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    SeriesMetadataStore::upsert_series_metadata(
        &store,
        pharos_core::SeriesMetadata {
            series_key: SHOW_B.into(),
            series_name: "Show B".into(),
            match_source: Some("search".into()),
            match_flag: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        store.flagged_series_keys().await.unwrap(),
        vec![SHOW_A.to_string()]
    );
    SeriesMetadataStore::upsert_series_metadata(
        &store,
        pharos_core::SeriesMetadata {
            series_key: SHOW_A.into(),
            series_name: "Show A".into(),
            match_source: Some("search".into()),
            match_flag: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let manual_ep = ep(9_300_003, "Show A - S01E02.mkv", Some(1996));
    let search_ep = ep(9_300_004, "Show A - S01E03.mkv", Some(1996));
    MediaStore::put(&store, manual_ep.clone()).await.unwrap();
    MediaStore::put(&store, search_ep.clone()).await.unwrap();
    MediaStore::set_item_match(
        &store,
        manual_ep.id,
        "tvdb",
        "123",
        "manual",
        Some(1.0),
        600,
    )
    .await
    .unwrap();
    MediaStore::set_item_match(
        &store,
        search_ep.id,
        "tvdb",
        "456",
        "search",
        Some(0.9),
        600,
    )
    .await
    .unwrap();
    assert!(store.clear_manual_matches(&[]).await.unwrap().is_empty());
    assert_eq!(
        store
            .clear_manual_matches(&[search_ep.id, manual_ep.id])
            .await
            .unwrap(),
        vec![(manual_ep.id, "123".to_string())]
    );
    let got_manual = MediaStore::get(&store, manual_ep.id).await.unwrap();
    assert_eq!(got_manual.match_source, None);
    assert_eq!(got_manual.match_provider, None);
    assert_eq!(got_manual.match_external_id, None);
    assert_eq!(got_manual.match_confidence, None);
    let got_search = MediaStore::get(&store, search_ep.id).await.unwrap();
    assert_eq!(got_search.match_source.as_deref(), Some("search"));
    assert_eq!(got_search.match_provider.as_deref(), Some("tvdb"));
    assert_eq!(got_search.match_external_id.as_deref(), Some("456"));
    assert_eq!(got_search.match_confidence, Some(0.9));

    let sweep = MediaStore::begin_scan(&store, std::path::Path::new(ROOT))
        .await
        .unwrap();
    MediaStore::sweep_unseen(&store, sweep, ROOT).await.unwrap();
}

/// `LyricsFlagStore` (051 FR-303): a repeat flag changes nothing, the admin
/// list is newest first with the song's and user's names, a clear drops one
/// song's flags only, and a deleted song takes its flags with it.
async fn run_lyrics_flag_conformance<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::LyricsFlagStore
        + Send
        + Sync,
{
    use pharos_core::{LyricsFlagReason as Why, LyricsFlagRow};
    let ann = user_record("flagger-ann");
    let ann = {
        let id = ann.id;
        UserStore::create(&store, ann).await.unwrap();
        id
    };
    let bo = user_record("flagger-bo");
    let bo = {
        let id = bo.id;
        UserStore::create(&store, bo).await.unwrap();
        id
    };
    let (a, b): (MediaId, MediaId) = (8_201, 8_202);
    for (id, title) in [(a, "Lantern Tide"), (b, "Paper Harbour")] {
        MediaStore::put(&store, media_item(id, title))
            .await
            .unwrap();
    }

    assert!(store.lyrics_flags().await.unwrap().is_empty());
    assert!(store
        .flag_lyrics(a, ann, Why::WrongSong, 100)
        .await
        .unwrap());
    assert!(
        !store
            .flag_lyrics(a, ann, Why::WrongSong, 500)
            .await
            .unwrap(),
        "flagging twice stores nothing more"
    );
    assert!(store
        .flag_lyrics(a, ann, Why::OutOfTime, 200)
        .await
        .unwrap());
    assert!(store.flag_lyrics(b, bo, Why::OutOfTime, 300).await.unwrap());
    assert!(store.flag_lyrics(a, bo, Why::WrongSong, 150).await.unwrap());

    let row =
        |item_id, item_name: &str, user_id, user_name: &str, reason, flagged_at| LyricsFlagRow {
            item_id,
            item_name: item_name.into(),
            user_id,
            user_name: user_name.into(),
            reason,
            flagged_at,
        };
    assert_eq!(
        store.lyrics_flags().await.unwrap(),
        vec![
            row(b, "Paper Harbour", bo, "flagger-bo", Why::OutOfTime, 300),
            row(a, "Lantern Tide", ann, "flagger-ann", Why::OutOfTime, 200),
            row(a, "Lantern Tide", bo, "flagger-bo", Why::WrongSong, 150),
            row(a, "Lantern Tide", ann, "flagger-ann", Why::WrongSong, 100),
        ],
        "newest first; the repeat kept the first flagged_at"
    );

    assert_eq!(store.clear_lyrics_flags(a).await.unwrap(), 3);
    assert_eq!(store.clear_lyrics_flags(a).await.unwrap(), 0);
    let left = store.lyrics_flags().await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].item_id, b);
    // After a clear the song can be flagged afresh.
    assert!(store
        .flag_lyrics(a, ann, Why::WrongSong, 400)
        .await
        .unwrap());

    // A swept song takes its flags with it.
    let sweep = MediaStore::begin_scan(&store, std::path::Path::new("/media/conformance"))
        .await
        .unwrap();
    MediaStore::sweep_unseen(&store, sweep, "/media/conformance")
        .await
        .unwrap();
    assert!(store.lyrics_flags().await.unwrap().is_empty());
}

/// `ReadPositionStore` (023): the contract that keeps a book's reading
/// position apart from its playback state (V354) and drives "Continue
/// reading".
async fn run_read_position_conformance<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::UserDataStore
        + pharos_core::ReadPositionStore
        + Send
        + Sync,
{
    use pharos_core::ReadPosition;
    let uid = user_record("reader");
    let uid = {
        let id = uid.id;
        UserStore::create(&store, uid).await.unwrap();
        id
    };
    let other = user_record("other");
    let other = {
        let id = other.id;
        UserStore::create(&store, other).await.unwrap();
        id
    };
    let (a, b, c): (MediaId, MediaId, MediaId) = (8_101, 8_102, 8_103);
    for (id, title) in [(a, "Book A"), (b, "Book B"), (c, "Book C")] {
        MediaStore::put(&store, media_item(id, title))
            .await
            .unwrap();
    }
    let pos = |locator: &str, fraction: f32, updated_at: i64| ReadPosition {
        locator: locator.into(),
        fraction,
        updated_at,
    };

    assert_eq!(store.get_read_position(uid, a).await.unwrap(), None);
    assert_eq!(
        store.read_positions_bulk(uid, &[a, b]).await.unwrap(),
        vec![None, None]
    );
    assert!(store
        .read_positions_bulk(uid, &[])
        .await
        .unwrap()
        .is_empty());

    store
        .set_read_position(uid, a, pos("epub:2:10", 0.25, 100))
        .await
        .unwrap();
    store
        .set_read_position(uid, b, pos("epub:0:0", 0.5, 300))
        .await
        .unwrap();
    store
        .set_read_position(uid, c, pos("epub:1:1", 0.0, 400))
        .await
        .unwrap();
    store
        .set_read_position(other, a, pos("epub:9:9", 0.9, 500))
        .await
        .unwrap();
    assert_eq!(
        store.get_read_position(uid, a).await.unwrap(),
        Some(pos("epub:2:10", 0.25, 100))
    );
    // A second save replaces the first.
    store
        .set_read_position(uid, a, pos("epub:3:0", 0.75, 200))
        .await
        .unwrap();
    assert_eq!(
        store
            .read_positions_bulk(uid, &[c, a, 9_999_999])
            .await
            .unwrap(),
        vec![
            Some(pos("epub:1:1", 0.0, 400)),
            Some(pos("epub:3:0", 0.75, 200)),
            None
        ]
    );

    // Newest reading wins (V1131): an older reading is kept out and reported,
    // an equal one is stored again (a retry).
    assert!(!store
        .set_read_position(uid, a, pos("epub:1:0", 0.1, 150))
        .await
        .unwrap());
    assert_eq!(
        store.get_read_position(uid, a).await.unwrap(),
        Some(pos("epub:3:0", 0.75, 200))
    );
    assert!(store
        .set_read_position(uid, a, pos("epub:3:0", 0.75, 200))
        .await
        .unwrap());

    // Part read: fraction above 0, newest save first, one user's own.
    assert_eq!(store.part_read_items(uid, 10).await.unwrap(), vec![b, a]);
    assert_eq!(store.part_read_items(uid, 1).await.unwrap(), vec![b]);
    assert_eq!(store.part_read_items(other, 10).await.unwrap(), vec![a]);

    // Saving a position does not touch the playback state, and a played book
    // drops out of the list without losing its position.
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, a).await.unwrap(),
        UserItemData::default()
    );
    UserDataStore::set_user_data(
        &store,
        uid,
        b,
        UserItemData {
            played: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(store.part_read_items(uid, 10).await.unwrap(), vec![a]);
    assert!(store.get_read_position(uid, b).await.unwrap().is_some());
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, b)
            .await
            .unwrap()
            .last_played_position_ticks,
        0
    );

    // V1391 — a book's other format folded into it as a version hands its
    // reading place over when it is the newer save, and only with its resume.
    let (kept, folded): (MediaId, MediaId) = (8_104, 8_105);
    for (id, title) in [(kept, "Book D"), (folded, "Book D copy")] {
        MediaStore::put(&store, media_item(id, title))
            .await
            .unwrap();
    }
    store
        .set_read_position(uid, kept, pos("epub1:2:0", 0.2, 1_700_000_100))
        .await
        .unwrap();
    store
        .set_read_position(uid, folded, pos("pdf1:9", 0.6, 1_700_000_200))
        .await
        .unwrap();
    store
        .set_read_position(other, folded, pos("pdf1:1", 0.1, 1_700_000_050))
        .await
        .unwrap();
    MediaStore::merge_user_data(&store, folded, kept, pharos_core::FoldResume::Drop)
        .await
        .unwrap();
    assert_eq!(
        store.get_read_position(uid, kept).await.unwrap(),
        Some(pos("epub1:2:0", 0.2, 1_700_000_100)),
        "a dropped resume leaves the place alone"
    );
    MediaStore::merge_user_data(&store, folded, kept, pharos_core::FoldResume::Carry)
        .await
        .unwrap();
    assert_eq!(
        store.get_read_position(uid, kept).await.unwrap(),
        Some(pos("pdf1:9", 0.6, 1_700_000_200)),
        "the newer save wins"
    );
    assert_eq!(
        store.get_read_position(other, kept).await.unwrap(),
        Some(pos("pdf1:1", 0.1, 1_700_000_050)),
        "a reader with no place on the item gets the folded one"
    );
    store
        .set_read_position(uid, kept, pos("epub1:7:0", 0.7, 1_700_000_300))
        .await
        .unwrap();
    MediaStore::merge_user_data(&store, folded, kept, pharos_core::FoldResume::Carry)
        .await
        .unwrap();
    assert_eq!(
        store.get_read_position(uid, kept).await.unwrap(),
        Some(pos("epub1:7:0", 0.7, 1_700_000_300)),
        "an older save never overwrites a newer one"
    );
}

/// A media item of its own for one annotation scenario.
async fn put_annotation_item<S: pharos_core::MediaStore>(store: &S, id: MediaId) {
    MediaStore::put(
        store,
        MediaItem {
            path: format!("/media/annotations/{id}.bin").into(),
            ..media_item(id, "Synthetic Book copy")
        },
    )
    .await
    .unwrap();
}

/// `AnnotationStore` (spec 051, V1587): one user's bookmarks, highlights and
/// notes, scoped by owner, capped per item, and gone with their user or item.
async fn run_annotation_conformance<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::AnnotationStore
        + Send
        + Sync,
{
    use pharos_core::{AddedAnnotation, AnnotationKind, NewAnnotation, RetiredCopy};
    let mut ids = Vec::new();
    for name in ["annotator", "stranger"] {
        let rec = user_record(name);
        ids.push(rec.id);
        UserStore::create(&store, rec).await.unwrap();
    }
    let (owner, stranger) = (ids[0], ids[1]);
    let (book, track, folded): (MediaId, MediaId, MediaId) = (8_201, 8_202, 8_203);
    for (id, title) in [
        (book, "Synthetic Book"),
        (track, "Synthetic Track"),
        (folded, "Synthetic Book copy"),
    ] {
        MediaStore::put(
            &store,
            MediaItem {
                path: format!("/media/annotations/{id}.bin").into(),
                ..media_item(id, title)
            },
        )
        .await
        .unwrap();
    }
    let added = |r: AddedAnnotation| match r {
        AddedAnnotation::Added(a) => a,
        AddedAnnotation::Full { held } => panic!("full at {held}"),
    };
    let new = |kind, locator: &str| NewAnnotation {
        kind,
        locator: locator.into(),
        position_ms: None,
        end_locator: None,
        quote: None,
        note: None,
    };

    assert!(store.annotations(owner, book).await.unwrap().is_empty());
    let mark = added(
        store
            .add_annotation(
                owner,
                book,
                new(AnnotationKind::Bookmark, "epub1:2:0"),
                1_000,
                3,
            )
            .await
            .unwrap(),
    );
    let highlight = added(
        store
            .add_annotation(
                owner,
                book,
                NewAnnotation {
                    end_locator: Some("epub1:2:40".into()),
                    quote: Some("synthetic quoted words".into()),
                    note: Some("first thought".into()),
                    ..new(AnnotationKind::Highlight, "epub1:2:10")
                },
                2_000,
                3,
            )
            .await
            .unwrap(),
    );
    let at_time = added(
        store
            .add_annotation(
                owner,
                track,
                NewAnnotation {
                    position_ms: Some(61_500),
                    ..new(AnnotationKind::Bookmark, "")
                },
                3_000,
                3,
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        (mark.item, mark.kind, mark.created_at_ms, mark.updated_at_ms),
        (book, AnnotationKind::Bookmark, 1_000, 1_000)
    );
    assert_eq!(highlight.quote.as_deref(), Some("synthetic quoted words"));
    assert_eq!(highlight.end_locator.as_deref(), Some("epub1:2:40"));
    assert_eq!(
        (at_time.position_ms, at_time.locator.as_str()),
        (Some(61_500), "")
    );
    // Oldest first, one item's only.
    assert_eq!(
        store.annotations(owner, book).await.unwrap(),
        vec![mark.clone(), highlight.clone()]
    );

    // The cap counts one user's rows on one item.
    added(
        store
            .add_annotation(
                owner,
                book,
                new(AnnotationKind::Bookmark, "epub1:3:0"),
                4_000,
                3,
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        store
            .add_annotation(
                owner,
                book,
                new(AnnotationKind::Bookmark, "epub1:4:0"),
                5_000,
                3
            )
            .await
            .unwrap(),
        AddedAnnotation::Full { held: 3 }
    );
    assert_eq!(store.annotations(owner, book).await.unwrap().len(), 3);
    added(
        store
            .add_annotation(
                stranger,
                book,
                new(AnnotationKind::Bookmark, "epub1:9:0"),
                5_000,
                3,
            )
            .await
            .unwrap(),
    );

    // Only the owner reads, edits or removes one.
    assert_eq!(
        store.annotation(stranger, highlight.id).await.unwrap(),
        None
    );
    assert_eq!(
        store
            .edit_annotation_note(stranger, highlight.id, Some("taken".into()), 6_000, None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .remove_annotation(stranger, highlight.id)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store.annotation(owner, highlight.id).await.unwrap(),
        Some(highlight.clone())
    );
    let edited = store
        .edit_annotation_note(
            owner,
            highlight.id,
            Some("second thought".into()),
            7_000,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            edited.note.as_deref(),
            edited.created_at_ms,
            edited.updated_at_ms
        ),
        (Some("second thought"), 2_000, 7_000)
    );
    let cleared = store
        .edit_annotation_note(owner, highlight.id, None, 8_000, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.note, None);
    assert_eq!(
        store
            .remove_annotation(owner, mark.id)
            .await
            .unwrap()
            .map(|a| a.id),
        Some(mark.id)
    );
    assert_eq!(store.remove_annotation(owner, mark.id).await.unwrap(), None);
    assert_eq!(store.annotations(owner, book).await.unwrap().len(), 2);

    // Merging user data copies no annotations, with or without the resume
    // point: retiring the copy does.
    added(
        store
            .add_annotation(owner, folded, new(AnnotationKind::Note, "pdf1:4"), 9_000, 3)
            .await
            .unwrap(),
    );
    added(
        store
            .add_annotation(
                owner,
                folded,
                NewAnnotation {
                    note: Some("a second note at the same place".into()),
                    ..new(AnnotationKind::Note, "pdf1:4")
                },
                9_000,
                3,
            )
            .await
            .unwrap(),
    );
    for resume in [FoldResume::Drop, FoldResume::Carry] {
        MediaStore::merge_user_data(&store, folded, book, resume)
            .await
            .unwrap();
        assert_eq!(store.annotations(owner, book).await.unwrap().len(), 2);
    }

    // The copy folds into two items: each gets both notes, which differ only
    // in their note (same kind, place and time).
    let sibling: MediaId = 8_204;
    put_annotation_item(&store, sibling).await;
    assert_eq!(
        store
            .retire_folded_copy(folded, &carry(&[book, sibling]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    let kinds: Vec<_> = store
        .annotations(owner, book)
        .await
        .unwrap()
        .into_iter()
        .map(|a| (a.kind, a.locator))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (AnnotationKind::Highlight, "epub1:2:10".to_owned()),
            (AnnotationKind::Bookmark, "epub1:3:0".to_owned()),
            (AnnotationKind::Note, "pdf1:4".to_owned()),
            (AnnotationKind::Note, "pdf1:4".to_owned()),
        ]
    );

    // A copy keeps its identity (its origin). Edit the first note's copy on
    // the book, and later the second note's copy on the sibling; folding the
    // sibling into the book then copies neither again, carries the later edit
    // onto the book's copy, and leaves the copy edited on the book as it is.
    let note_copy = |marks: Vec<pharos_core::Annotation>, text: Option<&str>| {
        marks
            .into_iter()
            .find(|a| a.kind == AnnotationKind::Note && a.note.as_deref() == text)
            .unwrap()
    };
    let on_book = note_copy(store.annotations(owner, book).await.unwrap(), None);
    store
        .edit_annotation_note(
            owner,
            on_book.id,
            Some("edited after the fold".into()),
            9_100,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let on_sibling = note_copy(
        store.annotations(owner, sibling).await.unwrap(),
        Some("a second note at the same place"),
    );
    store
        .edit_annotation_note(
            owner,
            on_sibling.id,
            Some("edited at the source".into()),
            9_300,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .retire_folded_copy(sibling, &carry(&[book]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    let mut notes: Vec<_> = store
        .annotations(owner, book)
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == AnnotationKind::Note)
        .map(|a| a.note)
        .collect();
    notes.sort();
    assert_eq!(
        notes,
        vec![
            Some("edited after the fold".to_owned()),
            Some("edited at the source".to_owned()),
        ],
        "a fold of a copy of a copy adds nothing and carries the newer edit"
    );

    // One already on the item in every field but its id is not copied.
    let same: MediaId = 8_205;
    put_annotation_item(&store, same).await;
    for item in [same, book] {
        added(
            store
                .add_annotation(
                    owner,
                    item,
                    new(AnnotationKind::Bookmark, "epub1:9:0"),
                    9_200,
                    6,
                )
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        store
            .retire_folded_copy(same, &carry(&[book]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    let marks = store.annotations(owner, book).await.unwrap();
    assert_eq!(
        marks.iter().filter(|a| a.locator == "epub1:9:0").count(),
        1,
        "{marks:?}"
    );
    assert_eq!(marks.len(), 5, "{marks:?}");
    // Tidy the extra rows so the counts below hold as before.
    for a in marks.iter().filter(|a| a.locator == "epub1:9:0") {
        store.remove_annotation(owner, a.id).await.unwrap();
    }

    // Two different notes at one place and one creation time, one on the
    // source and one on the destination, are two notes: both are there after
    // the fold.
    let shared_place: MediaId = 8_206;
    put_annotation_item(&store, shared_place).await;
    for (item, text) in [
        (shared_place, "a source note at a shared place"),
        (book, "a destination note at a shared place"),
    ] {
        added(
            store
                .add_annotation(
                    owner,
                    item,
                    NewAnnotation {
                        note: Some(text.into()),
                        ..new(AnnotationKind::Note, "pdf1:7")
                    },
                    9_350,
                    10_000,
                )
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        store
            .retire_folded_copy(shared_place, &carry(&[book]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    let mut shared: Vec<_> = store
        .annotations(owner, book)
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.locator == "pdf1:7")
        .map(|a| (a.created_at_ms, a.note))
        .collect();
    shared.sort();
    assert_eq!(
        shared,
        vec![
            (
                9_350,
                Some("a destination note at a shared place".to_owned())
            ),
            (9_350, Some("a source note at a shared place".to_owned())),
        ]
    );

    // A copy whose marks do not all fit under the per-item cap on one of the
    // items it folds into is kept, and nothing changes: not even on an item
    // with room for all of them.
    let (big, roomy): (MediaId, MediaId) = (8_207, 8_208);
    put_annotation_item(&store, big).await;
    put_annotation_item(&store, roomy).await;
    let before = store.annotations(owner, book).await.unwrap();
    let held = before.len();
    let cap = pharos_core::ANNOTATIONS_PER_ITEM as usize;
    for i in 0..cap {
        added(
            store
                .add_annotation(
                    owner,
                    big,
                    new(AnnotationKind::Bookmark, &format!("epub1:50:{i}")),
                    9_400 + i as i64,
                    10_000,
                )
                .await
                .unwrap(),
        );
    }
    let on_big = store.annotations(owner, big).await.unwrap();
    assert_eq!(store.annotations_left_out(big, &[roomy]).await.unwrap(), 0);
    assert_eq!(
        store
            .annotations_left_out(big, &[roomy, book])
            .await
            .unwrap(),
        held as u64
    );
    assert_eq!(
        store
            .retire_folded_copy(big, &carry(&[roomy, book]))
            .await
            .unwrap(),
        RetiredCopy::Kept {
            left_out: held as u64
        }
    );
    assert_eq!(store.annotations(owner, book).await.unwrap(), before);
    assert!(store.annotations(owner, roomy).await.unwrap().is_empty());
    MediaStore::get(&store, big).await.unwrap();
    assert_eq!(store.annotations(owner, big).await.unwrap(), on_big);
    // With exactly the room left, it folds, up to the cap.
    for a in &on_big[..held] {
        store.remove_annotation(owner, a.id).await.unwrap();
    }
    assert_eq!(
        store
            .retire_folded_copy(big, &carry(&[book]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    assert_eq!(store.annotations(owner, book).await.unwrap().len(), cap);

    // The cap holds when adds race on several connections: of eight adds at
    // one under the cap, one lands.
    let racing = futures_util::future::join_all((0..8).map(|i| {
        store.add_annotation(
            owner,
            track,
            NewAnnotation {
                position_ms: Some(i),
                ..new(AnnotationKind::Bookmark, "")
            },
            10_000,
            2,
        )
    }))
    .await;
    let landed = racing
        .into_iter()
        .filter(|r| matches!(r, Ok(AddedAnnotation::Added(_))))
        .count();
    assert_eq!(landed, 1, "the per-item cap let {landed} racing adds in");
    assert_eq!(store.annotations(owner, track).await.unwrap().len(), 2);

    // Deleting a user or an item leaves none of their rows behind.
    UserStore::delete(&store, stranger).await.unwrap();
    assert!(store.annotations(stranger, book).await.unwrap().is_empty());
    let root = std::path::Path::new("/media/annotations");
    let scan = MediaStore::begin_scan(&store, root).await.unwrap();
    let swept = MediaStore::sweep_unseen(&store, scan, "/media/annotations")
        .await
        .unwrap();
    assert!(swept.contains(&book) && swept.contains(&track), "{swept:?}");
    assert!(store.annotations(owner, book).await.unwrap().is_empty());
    assert!(store.annotations(owner, track).await.unwrap().is_empty());
    assert_eq!(store.annotation(owner, at_time.id).await.unwrap(), None);
}

/// V1587 — retiring a folded copy carries its marks to the item it folded
/// into and deletes the copy with its own marks, in one call.
async fn run_retire_carries_and_deletes<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::AnnotationStore
        + Send
        + Sync,
{
    use pharos_core::{AnnotationKind, DomainError, NewAnnotation, RetiredCopy};
    let (one, two) = (user_record("first reader"), user_record("second reader"));
    let users = [one.id, two.id];
    UserStore::create(&store, one).await.unwrap();
    UserStore::create(&store, two).await.unwrap();
    let (into, from): (MediaId, MediaId) = (8_501, 8_502);
    put_annotation_item(&store, into).await;
    put_annotation_item(&store, from).await;
    let mut source_ids = Vec::new();
    for (n, user) in users.into_iter().enumerate() {
        let added = store
            .add_annotation(
                user,
                from,
                NewAnnotation {
                    kind: AnnotationKind::Note,
                    locator: "pdf1:3".into(),
                    position_ms: None,
                    end_locator: None,
                    quote: None,
                    note: Some(format!("note {n}")),
                },
                100,
                2000,
            )
            .await
            .unwrap();
        let pharos_core::AddedAnnotation::Added(a) = added else {
            panic!("not added: {added:?}");
        };
        source_ids.push(a.id);
    }

    assert_eq!(
        store
            .retire_folded_copy(from, &carry(&[into]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    for (n, user) in users.into_iter().enumerate() {
        let notes: Vec<_> = store
            .annotations(user, into)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.note)
            .collect();
        assert_eq!(notes, vec![Some(format!("note {n}"))]);
        assert!(store.annotations(user, from).await.unwrap().is_empty());
        assert_eq!(store.annotation(user, source_ids[n]).await.unwrap(), None);
    }
    let gone = MediaStore::get(&store, from).await;
    assert!(matches!(gone, Err(DomainError::NotFound(_))), "{gone:?}");
    // A copy already gone is retired: nothing to carry, nothing added.
    assert_eq!(
        store
            .retire_folded_copy(from, &carry(&[into]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    assert_eq!(store.annotations(users[0], into).await.unwrap().len(), 1);
}

/// V1587 — a copy that folds into two items hands each its marks, once.
async fn run_retire_into_two_items<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::AnnotationStore
        + Send
        + Sync,
{
    use pharos_core::{AnnotationKind, DomainError, NewAnnotation, RetiredCopy};
    let rec = user_record("double reader");
    let owner = rec.id;
    UserStore::create(&store, rec).await.unwrap();
    let (first, second, from): (MediaId, MediaId, MediaId) = (8_511, 8_512, 8_513);
    for id in [first, second, from] {
        put_annotation_item(&store, id).await;
    }
    for locator in ["epub1:1:0", "epub1:2:0"] {
        store
            .add_annotation(
                owner,
                from,
                NewAnnotation {
                    kind: AnnotationKind::Bookmark,
                    locator: locator.into(),
                    position_ms: None,
                    end_locator: None,
                    quote: None,
                    note: None,
                },
                100,
                2000,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .retire_folded_copy(from, &carry(&[first, second]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    for into in [first, second] {
        let locators: Vec<_> = store
            .annotations(owner, into)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.locator)
            .collect();
        assert_eq!(locators, ["epub1:1:0", "epub1:2:0"], "item {into}");
    }
    let gone = MediaStore::get(&store, from).await;
    assert!(matches!(gone, Err(DomainError::NotFound(_))), "{gone:?}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_retire_carries_marks_and_deletes_the_copy() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_retire_carries_and_deletes(s).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_retire_into_two_items_carries_marks_once_to_each() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_retire_into_two_items(s).await;
}

/// V1587 — a retire merges the copy's viewing state in the same step as its
/// marks: a copy kept for want of room changes nothing, viewing state
/// included; the room is counted on what the insert takes after a note
/// refresh; and an add on a retired copy is answered as on a missing item.
async fn run_retire_state_goes_with_the_marks<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::UserDataStore
        + pharos_core::AnnotationStore
        + Send
        + Sync,
{
    use pharos_core::{AddedAnnotation, AnnotationKind, DomainError, NewAnnotation, RetiredCopy};
    let rec = user_record("state reader");
    let owner = rec.id;
    UserStore::create(&store, rec).await.unwrap();
    let mark = |locator: &str, note: Option<&str>| NewAnnotation {
        kind: AnnotationKind::Note,
        locator: locator.into(),
        position_ms: None,
        end_locator: None,
        quote: None,
        note: note.map(str::to_owned),
    };
    let add = |item: MediaId, m: NewAnnotation, at: i64| {
        let store = &store;
        async move {
            match store
                .add_annotation(owner, item, m, at, 10_000)
                .await
                .unwrap()
            {
                AddedAnnotation::Added(a) => a,
                other => panic!("not added: {other:?}"),
            }
        }
    };
    let favourite = UserItemData {
        is_favorite: true,
        ..Default::default()
    };
    let cap = pharos_core::ANNOTATIONS_PER_ITEM as usize;

    // Kept for want of room: the destination's viewing state is untouched.
    let (full, copy): (MediaId, MediaId) = (8_601, 8_602);
    put_annotation_item(&store, full).await;
    put_annotation_item(&store, copy).await;
    for i in 0..cap {
        add(full, mark(&format!("epub1:60:{i}"), None), 100).await;
    }
    add(copy, mark("epub1:61:0", Some("one more")), 100).await;
    UserDataStore::set_user_data(&store, owner, copy, favourite)
        .await
        .unwrap();
    assert_eq!(
        store
            .retire_folded_copy(copy, &carry(&[full]))
            .await
            .unwrap(),
        RetiredCopy::Kept { left_out: 1 }
    );
    assert!(
        !UserDataStore::get_user_data(&store, owner, full)
            .await
            .unwrap()
            .is_favorite,
        "a kept copy's viewing state was merged"
    );
    MediaStore::get(&store, copy).await.unwrap();

    // Retired: the viewing state goes with the marks, and an add on the copy
    // afterwards is answered as on a missing item.
    let (roomy, gone): (MediaId, MediaId) = (8_603, 8_604);
    put_annotation_item(&store, roomy).await;
    put_annotation_item(&store, gone).await;
    add(gone, mark("epub1:62:0", None), 100).await;
    UserDataStore::set_user_data(&store, owner, gone, favourite)
        .await
        .unwrap();
    assert_eq!(
        store
            .retire_folded_copy(gone, &carry(&[roomy]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    assert!(
        UserDataStore::get_user_data(&store, owner, roomy)
            .await
            .unwrap()
            .is_favorite
    );
    let late = store
        .add_annotation(owner, gone, mark("epub1:62:1", None), 200, 10_000)
        .await;
    assert!(
        matches!(late, Err(DomainError::NotFound(id)) if id == gone),
        "an add on a retired copy: {late:?}"
    );

    // The room is counted after the note refresh. `earlier` folds into both
    // `dest` and `src`, so each holds a copy of its mark (one origin). The
    // copy on `src` is then edited, and `src` gains a mark identical to the
    // destination's copy as it stands. Before the refresh that mark matches
    // the destination's copy and needs no room; the refresh gives the copy
    // the edited note, and the mark then needs a place a full item lacks.
    let (earlier, dest, src): (MediaId, MediaId, MediaId) = (8_605, 8_606, 8_607);
    for id in [earlier, dest, src] {
        put_annotation_item(&store, id).await;
    }
    add(earlier, mark("epub1:63:0", Some("first")), 300).await;
    assert_eq!(
        store
            .retire_folded_copy(earlier, &carry(&[dest, src]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    let on_src = store.annotations(owner, src).await.unwrap();
    store
        .edit_annotation_note(owner, on_src[0].id, Some("edited".into()), 400, None)
        .await
        .unwrap()
        .unwrap();
    add(src, mark("epub1:63:0", Some("first")), 300).await;
    for i in 1..cap {
        add(dest, mark(&format!("epub1:64:{i}"), None), 500).await;
    }
    assert_eq!(store.annotations(owner, dest).await.unwrap().len(), cap);
    assert_eq!(
        store
            .retire_folded_copy(src, &carry(&[dest]))
            .await
            .unwrap(),
        RetiredCopy::Kept { left_out: 1 },
        "a mark made distinct by the note refresh went past the cap"
    );
    assert_eq!(store.annotations(owner, dest).await.unwrap().len(), cap);

    // The other way round: a full destination's copy of a mark holds an old
    // note; the copy on the source was edited, and the source also holds a
    // mark identical to it. The refresh gives the destination's copy the new
    // note, the second mark then matches it, and the fold fits: counted
    // before the refresh it would need a place and be refused.
    let (earlier, dest, src): (MediaId, MediaId, MediaId) = (8_608, 8_609, 8_610);
    for id in [earlier, dest, src] {
        put_annotation_item(&store, id).await;
    }
    add(earlier, mark("epub1:65:0", Some("old")), 600).await;
    assert_eq!(
        store
            .retire_folded_copy(earlier, &carry(&[dest, src]))
            .await
            .unwrap(),
        RetiredCopy::Retired
    );
    let on_src = store.annotations(owner, src).await.unwrap();
    store
        .edit_annotation_note(owner, on_src[0].id, Some("new".into()), 700, None)
        .await
        .unwrap()
        .unwrap();
    add(src, mark("epub1:65:0", Some("new")), 600).await;
    for i in 1..cap {
        add(dest, mark(&format!("epub1:66:{i}"), None), 800).await;
    }
    assert_eq!(
        store.annotations_left_out(src, &[dest]).await.unwrap(),
        0,
        "the scanner's check counted before the note refresh"
    );
    assert_eq!(
        store
            .retire_folded_copy(src, &carry(&[dest]))
            .await
            .unwrap(),
        RetiredCopy::Retired,
        "a fold that fits after the note refresh was refused"
    );
    let notes: Vec<_> = store
        .annotations(owner, dest)
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.locator == "epub1:65:0")
        .map(|a| a.note)
        .collect();
    assert_eq!(notes, vec![Some("new".to_owned())]);
    assert_eq!(store.annotations(owner, dest).await.unwrap().len(), cap);

    // A destination note edited between the scanner's check and the retire:
    // the check saw a match, the edit ends it, and the retire, counting on
    // what it inserts, keeps the copy with nothing changed.
    let (dest, src): (MediaId, MediaId) = (8_611, 8_612);
    put_annotation_item(&store, dest).await;
    put_annotation_item(&store, src).await;
    add(src, mark("epub1:67:0", Some("same")), 900).await;
    let twin = add(dest, mark("epub1:67:0", Some("same")), 900).await;
    for i in 1..cap {
        add(dest, mark(&format!("epub1:68:{i}"), None), 900).await;
    }
    assert_eq!(store.annotations_left_out(src, &[dest]).await.unwrap(), 0);
    store
        .edit_annotation_note(owner, twin.id, Some("changed".into()), 950, None)
        .await
        .unwrap()
        .unwrap();
    let before = store.annotations(owner, dest).await.unwrap();
    assert_eq!(
        store
            .retire_folded_copy(src, &carry(&[dest]))
            .await
            .unwrap(),
        RetiredCopy::Kept { left_out: 1 },
        "an edit after the check let the retire pass the cap"
    );
    assert_eq!(store.annotations(owner, dest).await.unwrap(), before);
    MediaStore::get(&store, src).await.unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_retire_state_goes_with_the_marks() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_retire_state_goes_with_the_marks(s).await;
}

/// V1589: an edit that names the time the annotation was last changed is
/// written only while that is still its time, and every edit moves the time
/// forward, so a second edit in the same millisecond still refuses a stale
/// one.
async fn run_a_conditional_note_edit_never_overwrites_a_later_one<S>(store: S)
where
    S: pharos_core::MediaStore + pharos_core::UserStore + pharos_core::AnnotationStore,
{
    use pharos_core::{AddedAnnotation, AnnotationKind, NewAnnotation};
    let rec = user_record("conditional editor");
    let owner = rec.id;
    UserStore::create(&store, rec).await.unwrap();
    let item: MediaId = 8_801;
    put_annotation_item(&store, item).await;
    let first = match store
        .add_annotation(
            owner,
            item,
            NewAnnotation {
                kind: AnnotationKind::Highlight,
                locator: "kobo:r:1.0".into(),
                end_locator: Some("kobo:r:1.4".into()),
                position_ms: None,
                quote: None,
                note: Some("first".into()),
            },
            1_000,
            2_000,
        )
        .await
        .unwrap()
    {
        AddedAnnotation::Added(a) => a,
        other => panic!("{other:?}"),
    };
    // Another reader edits it, in the same millisecond as the add.
    let other = store
        .edit_annotation_note(owner, first.id, Some("other".into()), 1_000, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        other.updated_at_ms > first.updated_at_ms,
        "the time did not move"
    );
    // The retry, made against what was listed before, writes nothing.
    assert_eq!(
        store
            .edit_annotation_note(
                owner,
                first.id,
                Some("retry".into()),
                1_001,
                Some(first.updated_at_ms)
            )
            .await
            .unwrap(),
        None,
        "a stale edit overwrote a later one"
    );
    let now = store.annotation(owner, first.id).await.unwrap().unwrap();
    assert_eq!(now.note.as_deref(), Some("other"));
    // Against the current time, it is written.
    let written = store
        .edit_annotation_note(
            owner,
            first.id,
            Some("retry".into()),
            1_002,
            Some(now.updated_at_ms),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(written.note.as_deref(), Some("retry"));
}

#[tokio::test]
async fn sqlite_a_conditional_note_edit_never_overwrites_a_later_one() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_a_conditional_note_edit_never_overwrites_a_later_one(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_a_conditional_note_edit_never_overwrites_a_later_one() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_a_conditional_note_edit_never_overwrites_a_later_one: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "conditional_edit").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_a_conditional_note_edit_never_overwrites_a_later_one(p).await;
}

/// CR #1638 (ADR-0167): offline plays of one item racing on several
/// connections are accepted one at a time, so the item's history keeps the
/// newest 32 accepted ids: each accepted play is newer than the one before
/// it, so those are the 32 latest-dated of the plays stored, and every one
/// of them is still a repeat. The read-only check agrees, and writes
/// nothing.
async fn run_racing_offline_plays_keep_the_newest_accepted_ids<S>(store: S)
where
    S: pharos_core::MediaStore + pharos_core::UserStore + UserDataStore,
{
    use pharos_core::OfflineWrite::{Repeat, Stored};
    let rec = user_record("racing offline");
    let uid = rec.id;
    UserStore::create(&store, rec).await.unwrap();
    let item: MediaId = 8_901;
    MediaStore::put(&store, media_item(item, "Racing Item"))
        .await
        .unwrap();
    let play = |at: i64, record_id: u64| pharos_core::OfflinePlay {
        position_ticks: 1_000,
        finished: false,
        at,
        at_moved: false,
        record_id,
    };
    let mut stored: Vec<(i64, u64)> = Vec::new();
    // More than the history first, so the bound holds whatever the waves'
    // schedule accepts; then waves that race across it.
    for n in 0..33_i64 {
        let id = 1 + u64::try_from(n).unwrap();
        let w = store
            .record_offline_play(uid, item, play(1_700_000_000 + n, id))
            .await
            .unwrap();
        assert!(matches!(w, Stored(_)), "{w:?}");
        stored.push((1_700_000_000 + n, id));
    }
    for wave in 0..4_i64 {
        // Launched out of date order, so the order the plays reach the
        // store is not the order they can be accepted in.
        let plays: Vec<(i64, u64)> = [5_i64, 0, 7, 2, 9, 4, 11, 6, 1, 8, 3, 10]
            .into_iter()
            .map(|n| {
                let at = 1_700_001_000 + wave * 100 + n;
                (at, 1_000 + u64::try_from(wave * 100 + n).unwrap())
            })
            .collect();
        let answers = futures_util::future::join_all(
            plays
                .iter()
                .map(|&(at, id)| store.record_offline_play(uid, item, play(at, id))),
        )
        .await;
        for (&(at, id), answer) in plays.iter().zip(answers) {
            if matches!(answer.unwrap(), Stored(_)) {
                stored.push((at, id));
            }
        }
    }
    stored.sort_unstable();
    assert!(stored.len() > 32, "only {} stored", stored.len());
    let newest = &stored[stored.len() - 32..];
    for &(_, id) in newest {
        assert!(
            store.offline_record_accepted(uid, item, id).await.unwrap(),
            "{id} is among the newest 32 accepted"
        );
    }
    let before = UserDataStore::get_user_data(&store, uid, item)
        .await
        .unwrap();
    for &(_, id) in newest {
        let again = store
            .record_offline_play(uid, item, play(1_800_000_000, id))
            .await
            .unwrap();
        assert_eq!(again, Repeat, "{id}'s retry");
    }
    let (_, oldest) = stored[stored.len() - 33];
    assert!(!store
        .offline_record_accepted(uid, item, oldest)
        .await
        .unwrap());
    assert!(!store.offline_record_accepted(uid, item, 0).await.unwrap());
    assert_eq!(
        UserDataStore::get_user_data(&store, uid, item)
            .await
            .unwrap(),
        before,
        "a check or a repeat wrote"
    );
}

#[tokio::test]
async fn sqlite_racing_offline_plays_keep_the_newest_accepted_ids() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_racing_offline_plays_keep_the_newest_accepted_ids(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_racing_offline_plays_keep_the_newest_accepted_ids() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_racing_offline_plays_keep_the_newest_accepted_ids: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "racing_offline").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_racing_offline_plays_keep_the_newest_accepted_ids(p).await;
}

/// CR #1638 (ADR-0167): an offline play's write on postgres waits for the
/// user and item's advisory lock, so another replica's write in flight
/// (here a transaction holding the lock) is accepted, and its history id
/// taken, before this one takes its own. Then, past a prune, an id among
/// the newest 32 accepted is still a repeat.
/// Disarm check: with the lock removed from `record_offline_play`, the
/// write completes while the lock is held and this test fails.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_an_offline_play_waits_for_the_write_in_flight() {
    use pharos_core::OfflineWrite::{Repeat, Stored};
    use sqlx::Connection;
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_an_offline_play_waits_for_the_write_in_flight: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "offline_lock").await;
    let store = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    let rec = user_record("offline lock");
    let uid = rec.id;
    UserStore::create(&store, rec).await.unwrap();
    let item: MediaId = 8_902;
    MediaStore::put(&store, media_item(item, "Locked Item"))
        .await
        .unwrap();
    let play = |at: i64, record_id: u64| pharos_core::OfflinePlay {
        position_ticks: 1_000,
        finished: false,
        at,
        at_moved: false,
        record_id,
    };
    let (class, objid) = pharos_store_sqlx::postgres::offline_play_lock(uid, item).unwrap();
    let mut other = sqlx::postgres::PgConnection::connect(&url).await.unwrap();
    let mut held = other.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(class)
        .bind(objid)
        .execute(&mut *held)
        .await
        .unwrap();
    let write = store.record_offline_play(uid, item, play(1_700_000_100, 7));
    tokio::pin!(write);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), &mut write)
            .await
            .is_err(),
        "the write went ahead while another write held the lock"
    );
    // It waits on that lock, and has taken no history id meanwhile.
    let mut look = sqlx::postgres::PgConnection::connect(&url).await.unwrap();
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
           AND classid = $1::oid AND objid = $2::oid",
    )
    .bind(i64::from(class))
    .bind(i64::from(u32::from_ne_bytes(objid.to_ne_bytes())))
    .fetch_one(&mut look)
    .await
    .unwrap();
    assert_eq!(waiting, 1, "the write is not waiting on the offline lock");
    let taken: i64 = sqlx::query_scalar("SELECT count(*) FROM offline_record_history")
        .fetch_one(&mut look)
        .await
        .unwrap();
    assert_eq!(taken, 0, "an id was taken before the lock");
    held.commit().await.unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), write)
        .await
        .expect("the write went on once the lock was free")
        .unwrap();
    assert!(matches!(first, Stored(_)), "{first:?}");
    // 31 later records and a prune: 7 is still among the newest 32.
    for n in 0..31_i64 {
        let next = store
            .record_offline_play(
                uid,
                item,
                play(1_700_000_200 + n, 100 + u64::try_from(n).unwrap()),
            )
            .await
            .unwrap();
        assert!(matches!(next, Stored(_)), "{next:?}");
    }
    assert_eq!(
        store
            .record_offline_play(uid, item, play(1_800_000_000, 7))
            .await
            .unwrap(),
        Repeat,
        "a retained id is a repeat after the prune"
    );
    // One more and 7 is the oldest of 33: forgotten.
    let next = store
        .record_offline_play(uid, item, play(1_700_000_300, 200))
        .await
        .unwrap();
    assert!(matches!(next, Stored(_)), "{next:?}");
    assert!(!store.offline_record_accepted(uid, item, 7).await.unwrap());
}

/// V1587: a retire clears the copy's own translation rows and no other
/// item's, an orphan the sweep would clear included.
async fn run_retire_clears_only_its_translations<S>(store: S)
where
    S: pharos_core::MediaStore + MetadataTranslationStore,
{
    let (dest, copy, gone): (MediaId, MediaId, MediaId) = (8_701, 8_702, 8_799);
    put_annotation_item(&store, dest).await;
    put_annotation_item(&store, copy).await;
    let row = LocalizedText {
        language: "eng".into(),
        title: Some("t".into()),
        ..Default::default()
    };
    for id in [dest, copy, gone] {
        MetadataTranslationStore::upsert_translations(
            &store,
            &TranslationOwner::Item(id),
            std::slice::from_ref(&row),
            1,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        store
            .retire_folded_copy(copy, &carry(&[dest]))
            .await
            .unwrap(),
        pharos_core::RetiredCopy::Retired
    );
    let owners = [
        TranslationOwner::Item(dest),
        TranslationOwner::Item(copy),
        TranslationOwner::Item(gone),
    ];
    let left: Vec<_> =
        MetadataTranslationStore::translations_for(&store, &owners, &["eng".to_owned()], false)
            .await
            .unwrap()
            .into_iter()
            .map(|(owner, _)| owner)
            .collect();
    assert!(
        !left.contains(&TranslationOwner::Item(copy)),
        "the copy's rows stayed"
    );
    assert!(left.contains(&TranslationOwner::Item(dest)));
    assert!(
        left.contains(&TranslationOwner::Item(gone)),
        "a retire ran the table-wide orphan cleanup"
    );
}

#[tokio::test]
async fn sqlite_retire_clears_only_its_translations() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_retire_clears_only_its_translations(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_retire_clears_only_its_translations() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_retire_clears_only_its_translations: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "retire_translations").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_retire_clears_only_its_translations(p).await;
}

/// B98 / V1587: `sweep_would_abort` weighs exactly what the sweep would:
/// asked before a pass retires its folded copies, the guard counts them with
/// the other unseen rows.
async fn run_sweep_would_abort_weighs_as_the_sweep<S: pharos_core::MediaStore>(store: S) {
    for id in 1..=400u64 {
        let mut item = media_item(id, "T");
        item.path = format!("/guard/f{id}.mkv").into();
        MediaStore::put(&store, item).await.unwrap();
    }
    let scan = store
        .begin_scan(std::path::Path::new("/guard"))
        .await
        .unwrap();
    // 115 unseen of 400: over the floor and the fraction, as 25 copies
    // plus 90 other rows would be.
    for id in 116..=400u64 {
        store.mark_seen(id, scan, 1, 1).await.unwrap();
    }
    assert!(store.sweep_would_abort(scan, "/guard").await.unwrap());
    // With 25 rows out of the count (as copies retired first would be),
    // the sweep alone sees 90 and would go.
    for id in 1..=25u64 {
        store.mark_seen(id, scan, 1, 1).await.unwrap();
    }
    assert!(!store.sweep_would_abort(scan, "/guard").await.unwrap());
    let swept = store.sweep_unseen(scan, "/guard").await.unwrap();
    assert_eq!(swept.len(), 90, "the check and the sweep disagree");
}

#[tokio::test]
async fn sqlite_sweep_would_abort_weighs_as_the_sweep() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_sweep_would_abort_weighs_as_the_sweep(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_sweep_would_abort_weighs_as_the_sweep() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_sweep_would_abort_weighs_as_the_sweep: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "sweep_guard").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_sweep_would_abort_weighs_as_the_sweep(p).await;
}

/// V1587: `keep_seen` stamps a row as seen by the scan and nothing else,
/// so a copy kept without being read keeps its schema version and
/// last-scanned time (and is re-read when it needs to be) and its signature,
/// and the sweep leaves it.
async fn run_keep_seen_marks_only_seen<S: pharos_core::MediaStore>(store: S) {
    let mut item = media_item(8_901, "kept");
    item.path = "/kept/copy.mkv".into();
    MediaStore::put(&store, item).await.unwrap();
    // Never read by a scan: no schema version, never scanned.
    let before = store.scan_state(8_901).await.unwrap().unwrap();
    let scan = store
        .begin_scan(std::path::Path::new("/kept"))
        .await
        .unwrap();
    assert!(store.keep_seen(8_901, scan).await.unwrap());
    assert!(!store.keep_seen(8_999, scan).await.unwrap(), "no such row");
    let after = store.scan_state(8_901).await.unwrap().unwrap();
    assert_eq!(after.last_seen_scan_id, scan);
    assert_eq!(
        (
            after.file_mtime,
            after.file_size,
            after.last_scanned,
            after.probe_schema_version
        ),
        (
            before.file_mtime,
            before.file_size,
            before.last_scanned,
            before.probe_schema_version
        ),
        "keeping a copy advanced what says when it was read"
    );
    assert!(store.sweep_unseen(scan, "/kept").await.unwrap().is_empty());
}

#[tokio::test]
async fn sqlite_keep_seen_marks_only_seen() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_keep_seen_marks_only_seen(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_keep_seen_marks_only_seen() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_keep_seen_marks_only_seen: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "keep_seen").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_keep_seen_marks_only_seen(p).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_retire_state_goes_with_the_marks() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_retire_state_goes_with_the_marks: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "retire_state").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_retire_state_goes_with_the_marks(p).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_retire_carries_marks_and_deletes_the_copy() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_retire_carries_marks_and_deletes_the_copy: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "retire_carries").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_retire_carries_and_deletes(p).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_retire_into_two_items_carries_marks_once_to_each() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_retire_into_two_items_carries_marks_once_to_each: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "retire_two_items").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_retire_into_two_items(p).await;
}

/// V1587 — a fold and adds racing for the last room on an item never take
/// more than the per-item cap between them: retiring the copy counts and
/// inserts under the same per-(user, item) lock as an add (postgres; SQLite
/// has one writer at a time). The copy is either retired (it went first) or
/// kept whole (an add took some of its room first).
async fn run_annotation_fold_race_conformance<S>(store: S)
where
    S: pharos_core::MediaStore
        + pharos_core::UserStore
        + pharos_core::AnnotationStore
        + Send
        + Sync,
{
    use pharos_core::{AnnotationKind, NewAnnotation, RetiredCopy};
    let rec = user_record("racer");
    let owner = rec.id;
    UserStore::create(&store, rec).await.unwrap();
    let cap = pharos_core::ANNOTATIONS_PER_ITEM;
    let bookmark = |locator: String| NewAnnotation {
        kind: AnnotationKind::Bookmark,
        locator,
        position_ms: None,
        end_locator: None,
        quote: None,
        note: None,
    };
    for round in 0..3_u64 {
        let (into, from): (MediaId, MediaId) = (8_301 + 2 * round, 8_302 + 2 * round);
        for (id, title) in [(into, "Synthetic Race Book"), (from, "Synthetic Race Copy")] {
            MediaStore::put(
                &store,
                MediaItem {
                    path: format!("/media/annotation-race/{id}.bin").into(),
                    ..media_item(id, title)
                },
            )
            .await
            .unwrap();
        }
        for i in 0..cap - 2 {
            store
                .add_annotation(owner, into, bookmark(format!("epub1:1:{i}")), 1, cap)
                .await
                .unwrap();
        }
        for i in 0..2 {
            store
                .add_annotation(owner, from, bookmark(format!("epub1:9:{i}")), 1, cap)
                .await
                .unwrap();
        }
        let adds =
            futures_util::future::join_all((0..6).map(|i| {
                store.add_annotation(owner, into, bookmark(format!("epub1:5:{i}")), 2, cap)
            }));
        let into_ids = [into];
        let carried = carry(&into_ids);
        let fold = store.retire_folded_copy(from, &carried);
        let (adds, fold) = futures_util::join!(adds, fold);
        let fold = fold.unwrap();
        for a in adds {
            a.unwrap();
        }
        let marks = store.annotations(owner, into).await.unwrap();
        let held = marks.len();
        assert_eq!(
            held, cap as usize,
            "round {round}: a fold and adds took {held}"
        );
        let carried = marks
            .iter()
            .filter(|a| a.locator.starts_with("epub1:9:"))
            .count();
        let left = store.annotations(owner, from).await.unwrap().len();
        match fold {
            RetiredCopy::Retired => assert_eq!((carried, left), (2, 0), "round {round}"),
            RetiredCopy::Kept { .. } => assert_eq!((carried, left), (0, 2), "round {round}"),
            other => panic!("round {round}: {other:?}"),
        }
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_annotation_fold_race_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_annotation_fold_race_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_annotation_fold_race_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_annotation_fold_race_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "annotation_fold_race").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_annotation_fold_race_conformance(p).await;
}

/// The add lock's key, as `annotation_postgres` makes it.
#[cfg(feature = "postgres")]
fn add_lock_objid(user: UserId, item: MediaId) -> i32 {
    let mut objid: u32 = 0x811c_9dc5;
    for b in user.0.as_bytes().iter().chain(item.to_le_bytes().iter()) {
        objid ^= u32::from(*b);
        objid = objid.wrapping_mul(0x0100_0193);
    }
    objid as i32
}

/// A store on a database of its own with two users, a copy to retire holding
/// one mark of the first, and the item it folds into, with the first user's
/// add lock on that item held by another transaction: a retire started now
/// stops after it has locked the copy's row and marks.
#[cfg(feature = "postgres")]
struct BlockedRetire {
    store: pharos_store_sqlx::postgres::PostgresStore,
    owner: UserId,
    other: UserId,
    into: MediaId,
    from: MediaId,
    source: pharos_core::Annotation,
    holder: sqlx::Transaction<'static, sqlx::Postgres>,
}

#[cfg(feature = "postgres")]
async fn blocked_retire(url: &str, arm: &str, into: MediaId, from: MediaId) -> BlockedRetire {
    use pharos_core::{AddedAnnotation, AnnotationStore as _};
    let url = fresh_postgres_url(url, arm).await;
    let store = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    let (owner, other) = (user_record("locker"), user_record("latecomer"));
    let ids = (owner.id, other.id);
    UserStore::create(&store, owner).await.unwrap();
    UserStore::create(&store, other).await.unwrap();
    put_annotation_item(&store, into).await;
    put_annotation_item(&store, from).await;
    let added = store
        .add_annotation(ids.0, from, bare_bookmark("epub1:1:0"), 1, 2000)
        .await
        .unwrap();
    let AddedAnnotation::Added(source) = added else {
        panic!("not added: {added:?}");
    };
    let mut holder = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(0x414E_4E4F_i32)
        .bind(add_lock_objid(ids.0, into))
        .execute(&mut *holder)
        .await
        .unwrap();
    BlockedRetire {
        store,
        owner: ids.0,
        other: ids.1,
        into,
        from,
        source,
        holder,
    }
}

#[cfg(feature = "postgres")]
fn bare_bookmark(locator: &str) -> pharos_core::NewAnnotation {
    pharos_core::NewAnnotation {
        kind: pharos_core::AnnotationKind::Bookmark,
        locator: locator.into(),
        position_ms: None,
        end_locator: None,
        quote: None,
        note: None,
    }
}

/// V1587 — on postgres retiring a copy waits for the add lock of each user it
/// carries marks for on the destination, so it cannot count and insert
/// between an add's count and insert. A session holding that lock (as an add
/// does) keeps it waiting until it lets go.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_retire_waits_for_the_add_lock() {
    use pharos_core::{AnnotationStore as _, RetiredCopy};
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_retire_waits_for_the_add_lock: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let t = blocked_retire(&url, "retire_add_lock", 8_401, 8_402).await;
    let into = [t.into];
    let carried = carry(&into);
    let retire = t.store.retire_folded_copy(t.from, &carried);
    tokio::pin!(retire);
    let waited = tokio::time::timeout(std::time::Duration::from_millis(500), &mut retire).await;
    assert!(waited.is_err(), "the retire did not wait for the add lock");
    t.holder.commit().await.unwrap();
    assert_eq!(retire.await.unwrap(), RetiredCopy::Retired);
    assert_eq!(t.store.annotations(t.owner, t.into).await.unwrap().len(), 1);
}

/// V1587 — an add on a copy being retired waits for it and is then refused:
/// it never reports a mark saved that goes with the copy.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_an_add_on_a_retiring_copy_waits_and_is_refused() {
    use pharos_core::{AnnotationStore as _, RetiredCopy};
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_an_add_on_a_retiring_copy_waits_and_is_refused: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let t = blocked_retire(&url, "retire_vs_add", 8_411, 8_412).await;
    let into = [t.into];
    let carried = carry(&into);
    let retire = t.store.retire_folded_copy(t.from, &carried);
    tokio::pin!(retire);
    let waited = tokio::time::timeout(std::time::Duration::from_millis(300), &mut retire).await;
    assert!(waited.is_err(), "the retire was not blocked");
    let add = t
        .store
        .add_annotation(t.other, t.from, bare_bookmark("epub1:2:0"), 2, 2000);
    tokio::pin!(add);
    let waited = tokio::time::timeout(std::time::Duration::from_millis(300), &mut add).await;
    assert!(
        waited.is_err(),
        "an add on the retiring copy did not wait: {waited:?}"
    );
    t.holder.commit().await.unwrap();
    let (retired, added) = futures_util::join!(retire, add);
    assert_eq!(retired.unwrap(), RetiredCopy::Retired);
    assert!(
        matches!(&added, Err(pharos_core::DomainError::NotFound(id)) if *id == t.from),
        "{added:?}"
    );
    for item in [t.into, t.from] {
        assert!(t.store.annotations(t.other, item).await.unwrap().is_empty());
    }
    assert_eq!(t.store.annotations(t.owner, t.into).await.unwrap().len(), 1);
}

/// V1587 — a delete of a mark on a copy being retired waits for it and then
/// finds nothing: it is refused, not reported done and then undone by the
/// carried copy.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_a_delete_on_a_retiring_copy_waits_and_finds_nothing() {
    use pharos_core::{AnnotationStore as _, RetiredCopy};
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_a_delete_on_a_retiring_copy_waits_and_finds_nothing: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let t = blocked_retire(&url, "retire_vs_delete", 8_421, 8_422).await;
    let into = [t.into];
    let carried = carry(&into);
    let retire = t.store.retire_folded_copy(t.from, &carried);
    tokio::pin!(retire);
    let waited = tokio::time::timeout(std::time::Duration::from_millis(300), &mut retire).await;
    assert!(waited.is_err(), "the retire was not blocked");
    let remove = t.store.remove_annotation(t.owner, t.source.id);
    tokio::pin!(remove);
    let waited = tokio::time::timeout(std::time::Duration::from_millis(300), &mut remove).await;
    assert!(
        waited.is_err(),
        "a delete on the retiring copy did not wait: {waited:?}"
    );
    t.holder.commit().await.unwrap();
    let (retired, removed) = futures_util::join!(retire, remove);
    assert_eq!(retired.unwrap(), RetiredCopy::Retired);
    assert_eq!(removed.unwrap(), None);
    assert_eq!(t.store.annotations(t.owner, t.into).await.unwrap().len(), 1);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_annotation_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_annotation_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_annotation_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_annotation_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "annotation").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_annotation_conformance(p).await;
}

/// A database of its own for one postgres conformance arm, dropped and
/// recreated each run. The arms run side by side (nextest runs each test in its
/// own process) and each asserts on whole-table state, such as "newest three
/// items" or "the runtime config is still the default", so one shared database
/// let one arm's rows land in another's view mid-assertion, and a retry saw
/// the first try's rows.
#[cfg(feature = "postgres")]
async fn fresh_postgres_url(shared: &str, arm: &str) -> String {
    use sqlx::Connection;
    let (base, _) = shared.rsplit_once('/').expect("postgres url has a db path");
    let db = format!("pharos_conformance_{arm}");
    let mut admin = sqlx::postgres::PgConnection::connect(&format!("{base}/postgres"))
        .await
        .expect("connect postgres admin db");
    // DROP/CREATE DATABASE cannot run inside a transaction.
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {db}")))
        .execute(&mut admin)
        .await
        .expect("drop conformance db");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
        .execute(&mut admin)
        .await
        .expect("create conformance db");
    format!("{base}/{db}")
}

async fn series_row<S: SeriesMetadataStore>(store: &S, key: &str) -> SeriesMetadata {
    store
        .series_metadata_by_keys(&[key.to_string()])
        .await
        .unwrap()
        .remove(key)
        .unwrap()
}

/// ADR-0097 / V1030: an admin edit is written, locked, and kept by the
/// scan's put and the series enricher's upsert until it is unlocked.
async fn run_metadata_edit_conformance<S>(store: S)
where
    S: MediaStore + SeriesMetadataStore + MetadataEditStore,
{
    const ID: MediaId = 8_870_001;
    let scanned = |overview: &str| {
        let mut item = media_item(ID, "Scanned Title");
        item.metadata.overview = Some(overview.into());
        item.metadata.tagline = Some("Scanned tagline".into());
        item.metadata.production_year = Some(1998);
        item
    };
    MediaStore::put(&store, scanned("Scanned overview"))
        .await
        .unwrap();

    let edit = MetadataEdit {
        title: Some("Edited Title".into()),
        overview: Some(Some("Admin overview".into())),
        tagline: Some(None),
        community_rating: Some(Some(7.5)),
        premiere_date: Some(Some(900_000_000)),
        ..Default::default()
    };
    let locked = store
        .edit_metadata(&EditTarget::Item(ID), &edit)
        .await
        .unwrap();
    assert_eq!(locked, edit.fields());
    let got = MediaStore::get(&store, ID).await.unwrap();
    assert_eq!(got.title, "Edited Title");
    assert_eq!(got.metadata.overview.as_deref(), Some("Admin overview"));
    assert_eq!(got.metadata.tagline, None, "a cleared field stays cleared");
    assert_eq!(got.metadata.community_rating, Some(7.5));
    assert_eq!(got.metadata.premiere_date, Some(900_000_000));
    assert_eq!(got.locked, edit.fields());
    assert_eq!(
        store.stored_sort_name(ID).await.unwrap().as_deref(),
        Some(pharos_core::sort_name("Edited Title").as_str()),
        "an unlocked sort title follows a new title"
    );

    // A rescan writes everything it found except the locked columns.
    let mut rescan = scanned("Rescanned overview");
    rescan.metadata.production_year = Some(1999);
    rescan.metadata.community_rating = Some(3.0);
    MediaStore::put(&store, rescan.clone()).await.unwrap();
    let got = MediaStore::get(&store, ID).await.unwrap();
    assert_eq!(got.title, "Edited Title");
    assert_eq!(got.metadata.overview.as_deref(), Some("Admin overview"));
    assert_eq!(got.metadata.tagline, None);
    assert_eq!(got.metadata.community_rating, Some(7.5));
    assert_eq!(
        got.metadata.production_year,
        Some(1999),
        "unlocked fields refresh"
    );
    assert_eq!(got.locked, edit.fields(), "a put never touches the locks");
    assert_eq!(
        store.stored_sort_name(ID).await.unwrap().as_deref(),
        Some(pharos_core::sort_name("Edited Title").as_str()),
        "the sort title stays with the locked title, not the rescan's"
    );
    MediaStore::put_batch(&store, &[rescan.clone()])
        .await
        .unwrap();
    assert_eq!(
        MediaStore::get(&store, ID).await.unwrap().title,
        "Edited Title",
        "the batch put keeps locks too"
    );

    // Unlocking keeps the value until the next scan writes its own.
    let unlock: LockedFields = [EditableField::Overview].into_iter().collect();
    let locked = store
        .edit_metadata(
            &EditTarget::Item(ID),
            &MetadataEdit {
                unlock,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!locked.contains(EditableField::Overview));
    assert!(locked.contains(EditableField::Title));
    let got = MediaStore::get(&store, ID).await.unwrap();
    assert_eq!(got.metadata.overview.as_deref(), Some("Admin overview"));
    MediaStore::put(&store, rescan).await.unwrap();
    let got = MediaStore::get(&store, ID).await.unwrap();
    assert_eq!(got.metadata.overview.as_deref(), Some("Rescanned overview"));
    assert_eq!(got.title, "Edited Title");

    let sort = MetadataEdit {
        sort_name: Some(Some("title, edited".into())),
        ..Default::default()
    };
    store
        .edit_metadata(&EditTarget::Item(ID), &sort)
        .await
        .unwrap();
    MediaStore::put(&store, scanned("x")).await.unwrap();
    assert_eq!(
        store.stored_sort_name(ID).await.unwrap().as_deref(),
        Some("title, edited"),
        "a locked sort title survives a rescan"
    );

    let missing = store
        .edit_metadata(&EditTarget::Item(8_870_999), &edit)
        .await
        .unwrap_err();
    assert!(
        matches!(missing, pharos_core::DomainError::NotFound(_)),
        "{missing:?}"
    );

    // A show with no metadata row gets one; the enricher keeps what is locked.
    let show = EditTarget::Series {
        key: "conformance-edit-show".into(),
        name: "Edit Show".into(),
    };
    let series_edit = MetadataEdit {
        overview: Some(Some("Admin show overview".into())),
        genres: Some(vec!["Drama".into()]),
        ..Default::default()
    };
    let locked = store.edit_metadata(&show, &series_edit).await.unwrap();
    assert_eq!(locked, series_edit.fields());
    let key = "conformance-edit-show".to_string();
    let row = series_row(&store, &key).await;
    assert_eq!(row.series_name, "Edit Show");
    assert_eq!(row.overview.as_deref(), Some("Admin show overview"));
    assert_eq!(row.genres, vec!["Drama".to_string()]);
    assert_eq!(row.locked, series_edit.fields());
    store
        .upsert_series_metadata(SeriesMetadata {
            series_key: key.clone(),
            series_name: "Edit Show".into(),
            match_source: Some("search".into()),
            overview: Some("Provider overview".into()),
            genres: vec!["Comedy".into()],
            community_rating: Some(8.0),
            ..Default::default()
        })
        .await
        .unwrap();
    let row = series_row(&store, &key).await;
    assert_eq!(row.overview.as_deref(), Some("Admin show overview"));
    assert_eq!(row.genres, vec!["Drama".to_string()]);
    assert_eq!(
        row.community_rating,
        Some(8.0),
        "unlocked show fields refresh"
    );
    assert_eq!(row.match_source.as_deref(), Some("search"));
    assert_eq!(
        row.locked,
        series_edit.fields(),
        "the upsert never touches the locks"
    );
}

/// Spec 043 FR-011/FR-012: an admin's genre list on an item is written,
/// locked, and kept by every later relink until it is unlocked.
async fn run_item_genre_lock_conformance<S>(store: S)
where
    S: MediaStore + GenreStore + MetadataEditStore,
{
    const ID: MediaId = 8_871_001;
    MediaStore::put(&store, media_item(ID, "Book One"))
        .await
        .unwrap();
    store.link_item_genres(ID, &["Other".into()]).await.unwrap();

    let edit = MetadataEdit {
        genres: Some(vec!["Programming".into(), "Web".into()]),
        ..Default::default()
    };
    let locked = store
        .edit_metadata(&EditTarget::Item(ID), &edit)
        .await
        .unwrap();
    assert!(locked.contains(EditableField::Genres));
    assert_eq!(
        store.item_genre_names(ID).await.unwrap(),
        vec!["Programming".to_string(), "Web".to_string()]
    );

    // A rescan or an online fill relinks: the locked list stays.
    store
        .link_item_genres(ID, &["Fiction".into()])
        .await
        .unwrap();
    assert_eq!(
        store.item_genre_names(ID).await.unwrap(),
        vec!["Programming".to_string(), "Web".to_string()],
        "a locked genre list is written only by an admin edit"
    );
    MediaStore::put(&store, media_item(ID, "Book One"))
        .await
        .unwrap();
    assert!(
        MediaStore::get(&store, ID)
            .await
            .unwrap()
            .locked
            .contains(EditableField::Genres),
        "a put keeps the genre lock"
    );

    // An empty edit clears them, still locked.
    store
        .edit_metadata(
            &EditTarget::Item(ID),
            &MetadataEdit {
                genres: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(store.item_genre_names(ID).await.unwrap().is_empty());

    // Unlocked, the next relink writes again.
    let unlock: LockedFields = [EditableField::Genres].into_iter().collect();
    let locked = store
        .edit_metadata(
            &EditTarget::Item(ID),
            &MetadataEdit {
                unlock,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!locked.contains(EditableField::Genres));
    store
        .link_item_genres(ID, &["Fiction".into()])
        .await
        .unwrap();
    assert_eq!(
        store.item_genre_names(ID).await.unwrap(),
        vec!["Fiction".to_string()]
    );
}

/// 051 FR-401: `set_resume_position_if` writes the position alone, and only
/// over the row it expects.
async fn run_resume_position_conformance<S>(store: S)
where
    S: pharos_core::MediaStore + pharos_core::UserStore + pharos_core::UserDataStore + Send + Sync,
{
    use pharos_core::{ResumeMark, UserItemData};
    let rec = user_record("resumer");
    let uid = rec.id;
    UserStore::create(&store, rec).await.unwrap();
    let film: MediaId = 8_201;
    MediaStore::put(&store, media_item(film, "Film A"))
        .await
        .unwrap();
    let mark = |position_ticks, last_played_at| ResumeMark {
        position_ticks,
        last_played_at,
        played: false,
        play_count: 3,
    };
    // No row: nothing to match, nothing written.
    assert_eq!(
        store
            .set_resume_position_if(uid, film, 0, mark(0, 0))
            .await
            .unwrap(),
        None
    );
    let row = UserItemData {
        played: false,
        play_count: 3,
        last_played_position_ticks: 500,
        is_favorite: true,
        last_played_at: 1_000,
        audio_stream_index: Some(2),
        subtitle_stream_index: Some(-1),
    };
    store.set_user_data(uid, film, row).await.unwrap();
    // A stale expectation writes nothing.
    assert_eq!(
        store
            .set_resume_position_if(uid, film, 0, mark(400, 1_000))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .set_resume_position_if(uid, film, 0, mark(500, 999))
            .await
            .unwrap(),
        None
    );
    // So does one whose played flag or play count is out of date.
    for stale in [
        ResumeMark {
            played: true,
            ..mark(500, 1_000)
        },
        ResumeMark {
            play_count: 2,
            ..mark(500, 1_000)
        },
    ] {
        assert_eq!(
            store
                .set_resume_position_if(uid, film, 0, stale)
                .await
                .unwrap(),
            None
        );
    }
    // The matching one writes the position and leaves the rest.
    let cleared = UserItemData {
        last_played_position_ticks: 0,
        ..row
    };
    assert_eq!(
        store
            .set_resume_position_if(uid, film, 0, mark(500, 1_000))
            .await
            .unwrap(),
        Some(cleared)
    );
    assert_eq!(store.get_user_data(uid, film).await.unwrap(), cleared);
    assert_eq!(
        store
            .set_resume_position_if(uid, film, 500, mark(0, 1_000))
            .await
            .unwrap(),
        Some(row)
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_resume_position_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_resume_position_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_resume_position_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_resume_position_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "resume_position").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_resume_position_conformance(p).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_item_genre_lock_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_item_genre_lock_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_item_genre_lock_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_item_genre_lock_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "item_genre_lock").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_item_genre_lock_conformance(p).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_lyrics_flag_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_lyrics_flag_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_lyrics_flag_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_lyrics_flag_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "lyrics_flag").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_lyrics_flag_conformance(p).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_read_position_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_read_position_conformance(s).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_metadata_edit_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_metadata_edit_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_read_position_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_read_position_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "read_position").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_read_position_conformance(p).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_metadata_edit_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_metadata_edit_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "metadata_edit").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_metadata_edit_conformance(p).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_series_identity_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_series_identity_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_series_identity_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_series_identity_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "series_identity").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_series_identity_conformance(p).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    let pool = s.pool().clone();
    run_conformance(
        s,
        Box::new(move |sql| {
            let pool = pool.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        }),
    )
    .await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "main").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect_with(
        &url,
        pharos_store_sqlx::PoolConfig {
            max_connections: 5,
            acquire_timeout: std::time::Duration::from_secs(7),
        },
    )
    .await
    .expect("connect postgres");
    // B836 — a configured pool is the one the postgres store opens.
    assert_eq!(p.pool().options().get_max_connections(), 5);
    assert_eq!(
        p.pool().options().get_acquire_timeout(),
        std::time::Duration::from_secs(7)
    );
    let pool = p.pool().clone();
    run_conformance(
        p,
        Box::new(move |sql| {
            let pool = pool.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        }),
    )
    .await;
}

/// V1140 — the stale-art sweep's store reads and writes: keyset paging over the
/// servable artwork rows, a removed Primary clearing its flag and bumping the
/// art version, and re-admission that never reaches a manual match.
async fn run_artwork_repair_conformance<S: MediaStore>(store: S) {
    const NOW: i64 = 1_000;
    const TTL_CUTOFF: i64 = 500;
    for id in 1..=3 {
        store.put(media_item(id, "a film")).await.unwrap();
    }
    store
        .set_artwork(1, "Primary", "local", "/lib/one/poster.jpg")
        .await
        .unwrap();
    store
        .set_artwork(1, "Backdrop", "url", "https://example.invalid/one.jpg")
        .await
        .unwrap();
    store
        .set_artwork(2, "Backdrop", "TMDB", "/cache/two/backdrop.jpg")
        .await
        .unwrap();
    store
        .set_artwork(2, "Logo", "local", "/lib/two/logo.png")
        .await
        .unwrap();
    store
        .set_artwork(3, "Primary", "upload", "/cache/three/upload.jpg")
        .await
        .unwrap();

    // Pages of two over the servable rows in (item, role) order. The url and
    // upload rows are never served; the uppercase TMDB source still is.
    let keys = |rows: Vec<pharos_core::ArtworkRow>| {
        rows.into_iter()
            .map(|r| (r.item_id, r.role))
            .collect::<Vec<_>>()
    };
    let cursor =
        |rows: &[pharos_core::ArtworkRow]| rows.last().map(|r| (r.item_id, r.role.clone()));
    let first = store.servable_artwork_page(None, 2).await.unwrap();
    assert_eq!(
        keys(first.clone()),
        vec![(1, "Primary".to_owned()), (2, "Backdrop".to_owned())]
    );
    assert_eq!(first[1].source, "TMDB");
    let second = store
        .servable_artwork_page(cursor(&first), 2)
        .await
        .unwrap();
    assert_eq!(keys(second.clone()), vec![(2, "Logo".to_owned())]);
    let third = store
        .servable_artwork_page(cursor(&second), 2)
        .await
        .unwrap();
    assert!(third.is_empty(), "the page after the last row is empty");

    // A removed Primary clears has_primary_art and bumps art_version.
    let before = store.get(1).await.unwrap();
    assert!(before.has_primary_art);
    store
        .remove_dead_artwork(1, "Primary", false)
        .await
        .unwrap();
    let after = store.get(1).await.unwrap();
    assert!(!after.has_primary_art, "a removed Primary clears the flag");
    assert_eq!(
        after.art_version,
        before.art_version + 1,
        "a removal bumps the art version"
    );
    let rows = store.artwork_for(1).await.unwrap();
    assert!(rows.iter().all(|(role, _, _)| role != "Primary"));
    assert!(rows.iter().any(|(role, _, _)| role == "Backdrop"));

    // Re-admission: both items are matched and fresh, so neither is due.
    let ids = |items: Vec<MediaItem>| items.into_iter().map(|i| i.id).collect::<Vec<_>>();
    for (id, source) in [(2, "search"), (3, "manual")] {
        store
            .set_item_match(id, "tmdb", "ext-1", source, None, NOW)
            .await
            .unwrap();
    }
    let due = ids(store.items_needing_match(10, TTL_CUTOFF).await.unwrap());
    assert!(!due.contains(&2) && !due.contains(&3));

    // A search match is re-admitted by a dead row's removal.
    store
        .remove_dead_artwork(2, "Backdrop", true)
        .await
        .unwrap();
    let due = ids(store.items_needing_match(10, TTL_CUTOFF).await.unwrap());
    assert!(due.contains(&2), "a search match is re-admitted");

    // A manual match keeps its refresh stamp and is never re-admitted.
    store.remove_dead_artwork(3, "Primary", true).await.unwrap();
    assert!(store.artwork_for(3).await.unwrap().is_empty());
    assert_eq!(
        store.get(3).await.unwrap().metadata_refreshed_at,
        Some(NOW),
        "a manual match is never re-admitted"
    );
    let due = ids(store.items_needing_match(10, TTL_CUTOFF).await.unwrap());
    assert!(!due.contains(&3));
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_artwork_repair_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_artwork_repair_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_artwork_repair_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_artwork_repair_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "artwork_repair").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_artwork_repair_conformance(p).await;
}

/// `UserDataStore::started_items` (spec 038 FR-105): only the user's own
/// played or part-played rows of the asked kind, newest play first.
async fn run_started_items_conformance<S>(store: S)
where
    S: pharos_core::MediaStore + pharos_core::UserStore + pharos_core::UserDataStore,
{
    let uid = user_record("watcher");
    let uid = {
        let id = uid.id;
        UserStore::create(&store, uid).await.unwrap();
        id
    };
    let other = user_record("someone-else");
    let other = {
        let id = other.id;
        UserStore::create(&store, other).await.unwrap();
        id
    };
    let episode = |id: MediaId| MediaItem {
        kind: MediaKind::Episode,
        ..media_item(id, "An Episode")
    };
    for item in [
        episode(1),
        episode(2),
        episode(3),
        episode(4),
        media_item(5, "A Film"),
    ] {
        MediaStore::put(&store, item).await.unwrap();
    }
    let row = |played: bool, position: u64, at: i64| UserItemData {
        played,
        last_played_position_ticks: position,
        last_played_at: at,
        ..Default::default()
    };
    let rows = [
        (1, row(true, 0, 100)),
        (2, row(false, 500, 300)),
        // A favourite never played is not started.
        (
            3,
            UserItemData {
                is_favorite: true,
                ..Default::default()
            },
        ),
        (4, row(true, 0, 300)),
        (5, row(true, 0, 400)),
    ];
    for (id, data) in rows {
        UserDataStore::set_user_data(&store, uid, id, data)
            .await
            .unwrap();
    }
    UserDataStore::set_user_data(&store, other, 3, row(true, 0, 900))
        .await
        .unwrap();

    let got = UserDataStore::started_items(&store, uid, MediaKind::Episode)
        .await
        .unwrap();
    assert_eq!(
        got,
        [
            (4, row(true, 0, 300)),
            (2, row(false, 500, 300)),
            (1, row(true, 0, 100))
        ],
        "newest play first, ties by id, the film and the unplayed favourite left out"
    );
    assert!(
        UserDataStore::started_items(&store, other, MediaKind::Movie)
            .await
            .unwrap()
            .is_empty()
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_started_items_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_started_items_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_started_items_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_started_items_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "started_items").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_started_items_conformance(p).await;
}

/// B1594 / V1612 — the "match nothing" scope an account with no library
/// gets answers nothing from both `query` and `facets`, on both backends.
async fn run_match_nothing_scope_conformance<S: MediaStore>(store: S) {
    for id in [1, 2] {
        let mut item = media_item(id, "A Film");
        item.metadata.production_year = Some(2001);
        item.metadata.official_rating = Some("PG".into());
        MediaStore::put(&store, item).await.unwrap();
    }
    let req = pharos_core::FacetRequest::default();
    // Positive control: unscoped, both items and their facets are there.
    let open = MediaQuery::default();
    assert_eq!(MediaStore::query(&store, &open).await.unwrap().1, 2);
    assert!(!MediaStore::facets(&store, &open, &req)
        .await
        .unwrap()
        .years
        .is_empty());

    let mut nothing = MediaQuery::default();
    nothing.filters.ids_present = true;
    let (items, total) = MediaStore::query(&store, &nothing).await.unwrap();
    assert!(items.is_empty() && total == 0, "{items:?}");
    let facets = MediaStore::facets(&store, &nothing, &req).await.unwrap();
    assert_eq!(facets, pharos_core::MediaFacets::default());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_match_nothing_scope_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_match_nothing_scope_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_match_nothing_scope_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_match_nothing_scope_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "match_nothing_scope").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_match_nothing_scope_conformance(p).await;
}

/// FR-405 / V1585 — the description-language facet counts each item once per
/// language it, or its show, has text in; a recorded miss and an item out of
/// scope add nothing.
async fn run_description_language_facet_conformance<S>(store: S)
where
    S: MediaStore + MetadataTranslationStore,
{
    let film = media_item(1, "A Film");
    let mut keyed = media_item(2, "First");
    let mut legacy = media_item(3, "Second");
    for (item, folder) in [(&mut keyed, Some("/tv/Show")), (&mut legacy, None)] {
        item.kind = MediaKind::Episode;
        item.series = Some(pharos_core::SeriesInfo {
            series_name: "Show".into(),
            season_number: Some(1),
            episode_number: Some(1),
            series_folder: folder.map(Into::into),
            ..Default::default()
        });
    }
    for item in [film, keyed, legacy] {
        MediaStore::put(&store, item).await.unwrap();
    }
    let text = |language: &str, overview: Option<&str>| LocalizedText {
        language: language.into(),
        title: Some("A title".into()),
        overview: overview.map(Into::into),
        is_original: false,
    };
    for (owner, texts) in [
        (
            TranslationOwner::Item(1),
            vec![text("ell", Some("Words.")), text("swe", None)],
        ),
        (
            TranslationOwner::Item(2),
            vec![text("nld", Some("Words.")), text("tur", Some("  "))],
        ),
        (
            TranslationOwner::Series("/tv/Show".into()),
            vec![text("nld", Some("Words.")), text("ell", Some("Words."))],
        ),
        (
            TranslationOwner::Series("Show".into()),
            vec![text("kor", Some("Words."))],
        ),
        (
            TranslationOwner::Series("/tv/Gone".into()),
            vec![text("pol", Some("Words."))],
        ),
    ] {
        MetadataTranslationStore::upsert_translations(&store, &owner, &texts, 1_000)
            .await
            .unwrap();
    }
    let req = pharos_core::FacetRequest {
        description_languages: true,
        ..Default::default()
    };
    let mut scoped = MediaQuery::default();
    scoped.filters.exclude_kinds = vec![MediaKind::Episode];
    let mut seen = Vec::new();
    for base in [MediaQuery::default(), scoped] {
        let facets = MediaStore::facets(&store, &base, &req).await.unwrap();
        assert!(facets.audio_languages.is_empty() && facets.subtitle_languages.is_empty());
        seen.push(
            facets
                .description_languages
                .into_iter()
                .map(|f| (f.value, f.count))
                .collect::<Vec<_>>(),
        );
    }
    let want = |v: &[(&str, u32)]| -> Vec<(String, u32)> {
        v.iter().map(|(l, c)| ((*l).to_owned(), *c)).collect()
    };
    assert_eq!(seen[0], want(&[("ell", 2), ("kor", 1), ("nld", 1)]));
    assert_eq!(seen[1], want(&[("ell", 1)]), "only the film is in scope");
}

/// FR-405 / V1585: the languages of the files grouped under an item are
/// listed apart from the item's own, within the scope; a grouped file not
/// probed yet, an untagged track and an item with no group add nothing.
async fn run_edition_language_facet_conformance<S: MediaStore>(store: S) {
    let audio = |l: Option<&str>| pharos_core::AudioTrack {
        language: l.map(Into::into),
        ..Default::default()
    };
    let edition = |id: &str, probe: Option<MediaProbe>| pharos_core::AlternateMediaSource {
        id: id.into(),
        path: format!("/m/{id}.mkv").into(),
        probe: probe.map(Box::new),
        ..Default::default()
    };
    let mut film = media_item(1, "A Film");
    film.probe.audio_tracks = vec![audio(Some("eng"))];
    film.probe.alternate_sources = vec![
        edition(
            "a",
            Some(MediaProbe {
                audio_tracks: vec![audio(Some("ELL")), audio(None), audio(Some(" "))],
                subtitle_tracks: vec![pharos_core::SubtitleTrack {
                    language: Some("swe".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        ),
        edition("b", None),
    ];
    let mut other = media_item(2, "Another");
    other.kind = MediaKind::Episode;
    other.probe.alternate_sources = vec![edition(
        "c",
        Some(MediaProbe {
            audio_tracks: vec![audio(Some("kor"))],
            ..Default::default()
        }),
    )];
    for item in [film, other, media_item(3, "Alone")] {
        MediaStore::put(&store, item).await.unwrap();
    }
    let req = pharos_core::FacetRequest {
        audio_languages: true,
        edition_languages: true,
        ..Default::default()
    };
    let fold = |v: Vec<pharos_core::FacetValue>| {
        let mut v: Vec<(String, u32)> = v
            .into_iter()
            .map(|f| (pharos_core::language::canonical_language(&f.value), f.count))
            .collect();
        v.sort();
        v
    };
    let mut scoped = MediaQuery::default();
    scoped.filters.exclude_kinds = vec![MediaKind::Episode];
    let one = |l: &str| (l.to_owned(), 1);
    for (base, audio) in [
        (MediaQuery::default(), vec![one("gre"), one("kor")]),
        (scoped, vec![one("gre")]),
    ] {
        let f = MediaStore::facets(&store, &base, &req).await.unwrap();
        assert_eq!(fold(f.audio_languages), [one("eng")]);
        assert_eq!(fold(f.edition_audio_languages), audio);
        assert_eq!(fold(f.edition_subtitle_languages), [one("swe")]);
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_edition_language_facet_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_edition_language_facet_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_edition_language_facet_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_edition_language_facet_conformance: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "edition_language_facet").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_edition_language_facet_conformance(p).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_description_language_facet_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_description_language_facet_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_description_language_facet_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_description_language_facet_conformance: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "description_language_facet").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_description_language_facet_conformance(p).await;
}

/// V1392 — a course lesson's row, and a course made only of them, are
/// never asked to match online; a show beside them still is.
async fn run_course_rows_are_never_asked_to_match<S>(store: S)
where
    S: MediaStore + SeriesMetadataStore,
{
    let episode = |id: u64, show: &str| {
        let mut ep = media_item(MediaId::from(id), &format!("{show} 1"));
        ep.kind = MediaKind::Episode;
        ep.path = format!("/media/{show}/01 - Start.mp4").into();
        ep.series = Some(SeriesInfo {
            series_name: show.into(),
            season_number: Some(1),
            episode_number: Some(1),
            series_folder: Some(format!("/media/{show}")),
            series_year: None,
            series_key: None,
        });
        ep
    };
    MediaStore::put(&store, episode(1, "Intro to Widgets"))
        .await
        .unwrap();
    MediaStore::put(&store, episode(2, "Show A")).await.unwrap();
    store
        .set_item_match(1, "local", "", "course", None, 0)
        .await
        .unwrap();
    for show in ["Intro to Widgets", "Show A"] {
        SeriesMetadataStore::upsert_series_metadata(
            &store,
            SeriesMetadata {
                series_key: format!("/media/{show}"),
                series_name: show.into(),
                match_source: Some("search".into()),
                metadata_refreshed_at: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    let shows: Vec<String> = SeriesMetadataStore::series_needing_match(&store, 10, i64::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.series_key)
        .collect();
    assert_eq!(shows, ["/media/Show A"], "a course is never matched");
    let items: Vec<MediaId> = MediaStore::items_needing_match(&store, 10, i64::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(items, [2], "a lesson is never matched");
}

/// FR-906 / V1606 (ADR-0170) — an extra is stored like any item but left out
/// of every listing, search and online match unless its owner's page asks
/// for it; a rescan can set AND clear the mark; `list()` still sees it.
async fn run_extras_conformance<S: MediaStore>(store: S) {
    let extra = |id: u64, title: &str, owner: &str, stem: Option<&str>| {
        let mut it = media_item(id, title);
        it.path = format!("{owner}/{title}-trailer.mkv").into();
        it.extra = Some(pharos_core::ExtraOf {
            kind: pharos_core::ExtraKind::Trailer,
            owner_folder: owner.into(),
            owner_stem: stem.map(str::to_owned),
        });
        it
    };
    let mut film = media_item(1, "Film AB (1999)");
    film.path = "/media/Film AB (1999)/Film AB (1999).mkv".into();
    let mut ep = media_item(2, "Show CD S01E01");
    ep.kind = MediaKind::Episode;
    ep.path = "/media/Show CD/Season 1/e01.mkv".into();
    ep.series = Some(SeriesInfo {
        series_name: "Show CD".into(),
        season_number: Some(1),
        episode_number: Some(1),
        series_folder: Some("/media/Show CD".into()),
        series_year: None,
        series_key: None,
    });
    let own = extra(
        3,
        "Zephyrquux Teaser",
        "/media/Film AB (1999)",
        Some("film ab (1999)"),
    );
    let other = extra(4, "Zephyrquux Other", "/media/Elsewhere", None);
    for it in [&film, &ep, &own, &other] {
        MediaStore::put(&store, it.clone()).await.unwrap();
    }
    let ids = |items: Vec<MediaItem>| {
        let mut v: Vec<MediaId> = items.into_iter().map(|i| i.id).collect();
        v.sort_unstable();
        v
    };

    // (a) a default query leaves every extra out.
    let (items, total) = MediaStore::query(&store, &MediaQuery::default())
        .await
        .unwrap();
    assert_eq!(ids(items), [1, 2], "a default query returns no extras");
    assert_eq!(total, 2);

    // (b) search leaves them out, on both the FTS and the substring arm.
    for term in ["Zephyrquux", "quux"] {
        let q = pharos_core::SearchQuery {
            term: term.into(),
            kinds: Vec::new(),
            limit: 10,
            offset: 0,
        };
        let (hits, total) = MediaStore::search(&store, &q).await.unwrap();
        assert!(hits.is_empty(), "search {term:?} returned an extra");
        assert_eq!(total, 0, "search total {term:?} counts an extra");
    }

    // (c) the owner's page asks for exactly its own extras, round-tripped.
    let mut q = MediaQuery::default();
    q.filters.extras_of = Some("/media/Film AB (1999)".into());
    let (items, total) = MediaStore::query(&store, &q).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, 3);
    assert_eq!(items[0].extra, own.extra, "ExtraOf round-trips");
    let (items, _) = MediaStore::query(&store, &{
        let mut q = MediaQuery::default();
        q.filters.extras_of = Some("/media/Elsewhere".into());
        q
    })
    .await
    .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].extra.as_ref().unwrap().owner_stem, None);

    // An extra is never asked to match online.
    // A query that names its items by id gets the extras it names.
    let (items, _) = MediaStore::query(&store, &{
        let mut q = MediaQuery::default();
        q.filters.ids = vec![1, 3];
        q.filters.ids_present = true;
        q
    })
    .await
    .unwrap();
    assert_eq!(ids(items), [1, 3], "Ids= reaches an extra");

    let to_match = MediaStore::items_needing_match(&store, 10, i64::MAX)
        .await
        .unwrap();
    assert_eq!(ids(to_match), [1], "an extra is never matched");

    // (e) list() is for maintenance and still returns the extras.
    let all = MediaStore::list(&store).await.unwrap();
    assert_eq!(ids(all), [1, 2, 3, 4]);

    // (d) a rescan that no longer classifies the file clears the mark.
    let mut cleared = own.clone();
    cleared.extra = None;
    MediaStore::put(&store, cleared).await.unwrap();
    let (items, _) = MediaStore::query(&store, &MediaQuery::default())
        .await
        .unwrap();
    assert_eq!(ids(items), [1, 2, 3], "a cleared extra lists again");
    let got = MediaStore::get(&store, 3).await.unwrap();
    assert_eq!(got.extra, None);
    // ...and a rescan can set it again.
    MediaStore::put(&store, own.clone()).await.unwrap();
    let got = MediaStore::get(&store, 3).await.unwrap();
    assert_eq!(got.extra, own.extra);

    // (f) V1608: under a parental or tag scope a named extra (which has no
    // rating or tags of its own) is left out, unless the server judged it
    // by its owner first; then the scope's tests pass it.
    // A row a scan has stamped (not one marked to be read again).
    MediaStore::mark_seen(&store, 3, 1, 1_700_000_000, 1024)
        .await
        .unwrap();
    let vetted_own = pharos_core::VettedExtra {
        id: 3,
        owner_folder: "/media/Film AB (1999)".into(),
        owner_stem: Some("film ab (1999)".into()),
    };
    let scoped = |checked: bool,
                  parental: Option<pharos_core::ParentalScope>,
                  tags: Option<pharos_core::TagScope>| {
        let mut q = MediaQuery::default();
        q.filters.ids = vec![1, 3];
        q.filters.ids_present = true;
        if checked {
            q.filters.extras_vetted = vec![vetted_own.clone()];
        }
        q.parental = parental;
        q.tag_scope = tags;
        q
    };
    let unrated_ok = pharos_core::ParentalScope {
        allowed_ratings_lc: Vec::new(),
        block_unrated: false,
    };
    let unrated_blocked = pharos_core::ParentalScope {
        allowed_ratings_lc: Vec::new(),
        block_unrated: true,
    };
    let only_x = pharos_core::TagScope {
        blocked_lc: Vec::new(),
        allowed_lc: vec!["x".into()],
    };
    for (q, want, why) in [
        (
            scoped(false, Some(unrated_ok.clone()), None),
            vec![1],
            "unjudged extra left out",
        ),
        (
            scoped(true, Some(unrated_ok), None),
            vec![1, 3],
            "judged extra kept",
        ),
        (
            scoped(true, Some(unrated_blocked.clone()), None),
            vec![3],
            "judged extra passes the cap",
        ),
        (
            scoped(false, Some(unrated_blocked), None),
            vec![],
            "nothing passes",
        ),
        (
            scoped(true, None, Some(only_x.clone())),
            vec![3],
            "judged extra passes the allow-list",
        ),
        (
            scoped(false, None, Some(only_x)),
            vec![],
            "unjudged extra fails closed",
        ),
    ] {
        let (items, total) = MediaStore::query(&store, &q).await.unwrap();
        assert_eq!(ids(items), want, "{why}");
        assert_eq!(total as usize, want.len(), "{why}: total");
    }
    // A vetted extra passes only while its row holds the owner it was judged
    // by: one given another owner, made no extra, or marked to be read again
    // between the check and the query is not let through on the old verdict.
    let judged = || {
        let mut q = MediaQuery::default();
        q.filters.ids = vec![3];
        q.filters.ids_present = true;
        q.filters.extras_vetted = vec![vetted_own.clone()];
        q.parental = Some(pharos_core::ParentalScope {
            allowed_ratings_lc: Vec::new(),
            block_unrated: true,
        });
        q
    };
    let (items, _) = MediaStore::query(&store, &judged()).await.unwrap();
    assert_eq!(ids(items), [3], "as judged");
    // Past SQLite's expression depth (1000): a long vetted list is one
    // set match, not an OR arm per extra.
    let mut long = judged();
    long.filters.extras_vetted = (0..1500)
        .map(|i| pharos_core::VettedExtra {
            id: 100_000 + i,
            owner_folder: format!("/media/Other {i}"),
            owner_stem: None,
        })
        .chain(std::iter::once(vetted_own.clone()))
        .collect();
    let (items, _) = MediaStore::query(&store, &long).await.unwrap();
    assert_eq!(ids(items), [3], "a long vetted list");
    let mut moved = own.clone();
    moved.extra = Some(pharos_core::ExtraOf {
        owner_folder: "/media/Elsewhere".into(),
        ..own.extra.clone().unwrap()
    });
    MediaStore::put(&store, moved).await.unwrap();
    let (items, _) = MediaStore::query(&store, &judged()).await.unwrap();
    assert_eq!(
        ids(items),
        Vec::<MediaId>::new(),
        "owner changed after the check"
    );
    let mut restemmed = own.clone();
    restemmed.extra = Some(pharos_core::ExtraOf {
        owner_stem: None,
        ..own.extra.clone().unwrap()
    });
    MediaStore::put(&store, restemmed).await.unwrap();
    let (items, _) = MediaStore::query(&store, &judged()).await.unwrap();
    assert_eq!(
        ids(items),
        Vec::<MediaId>::new(),
        "owner film changed after the check"
    );
    MediaStore::put(&store, own.clone()).await.unwrap();
    MediaStore::mark_for_reprobe(&store, 3, 1).await.unwrap();
    let (items, _) = MediaStore::query(&store, &judged()).await.unwrap();
    assert_eq!(ids(items), Vec::<MediaId>::new(), "marked to be read again");
    MediaStore::put(&store, own.clone()).await.unwrap();
    MediaStore::mark_seen(&store, 3, 2, 1_700_000_000, 1024)
        .await
        .unwrap();
    let (items, _) = MediaStore::query(&store, &judged()).await.unwrap();
    assert_eq!(ids(items), [3], "probed again");
    // A move that changes what it is an extra of writes the new path and the
    // mark in one statement: read at once, the row is never at its new path
    // unmarked, so a vetted query no longer lets it through.
    MediaStore::rebind_path_for_reprobe(
        &store,
        3,
        std::path::Path::new("/media/Elsewhere/Trailers/Zephyrquux Teaser.mkv"),
        3,
    )
    .await
    .unwrap();
    let got = MediaStore::get(&store, 3).await.unwrap();
    assert_eq!(
        got.path,
        std::path::Path::new("/media/Elsewhere/Trailers/Zephyrquux Teaser.mkv")
    );
    let state = MediaStore::scan_state(&store, 3).await.unwrap().unwrap();
    assert_eq!(state.probe_schema_version, 0, "moved and marked together");
    assert_eq!(state.last_seen_scan_id, 3);
    let (items, _) = MediaStore::query(&store, &judged()).await.unwrap();
    assert_eq!(ids(items), Vec::<MediaId>::new(), "not served while marked");
    MediaStore::put(&store, own.clone()).await.unwrap();
    MediaStore::mark_seen(&store, 3, 4, 1_700_000_000, 1024)
        .await
        .unwrap();

    // The guarded rebind moves the row only while it is the extra the
    // caller read; once reclassified it writes nothing and says so.
    let elsewhere = std::path::Path::new("/media/Elsewhere/Zephyrquux Teaser.mkv");
    let other_owner = pharos_core::ExtraOf {
        owner_folder: "/media/Elsewhere".into(),
        ..own.extra.clone().unwrap()
    };
    assert!(
        !MediaStore::rebind_path_if_extra_is(&store, 3, elsewhere, Some(&other_owner))
            .await
            .unwrap(),
        "reclassified since the read"
    );
    assert!(
        !MediaStore::rebind_path_if_extra_is(&store, 3, elsewhere, None)
            .await
            .unwrap(),
        "an extra now, not when read"
    );
    assert_eq!(MediaStore::get(&store, 3).await.unwrap().path, own.path);
    assert!(
        MediaStore::rebind_path_if_extra_is(&store, 3, elsewhere, own.extra.as_ref())
            .await
            .unwrap(),
        "as read"
    );
    assert_eq!(MediaStore::get(&store, 3).await.unwrap().path, elsewhere);
    assert!(
        MediaStore::rebind_path_if_extra_is(&store, 999_999, elsewhere, None)
            .await
            .unwrap(),
        "no row is no conflict"
    );
    MediaStore::put(&store, own.clone()).await.unwrap();
    MediaStore::mark_seen(&store, 3, 5, 1_700_000_000, 1024)
        .await
        .unwrap();

    // extras_settled leaves out an owner's extra marked to be read again.
    let settled = |on: bool| {
        let mut q = MediaQuery::default();
        q.filters.extras_of = Some("/media/Film AB (1999)".into());
        q.filters.extras_settled = on;
        q
    };
    let (items, _) = MediaStore::query(&store, &settled(true)).await.unwrap();
    assert_eq!(ids(items), [3], "settled");
    MediaStore::mark_for_reprobe(&store, 3, 6).await.unwrap();
    let (items, _) = MediaStore::query(&store, &settled(true)).await.unwrap();
    assert_eq!(ids(items), Vec::<MediaId>::new(), "marked: left out");
    let (items, _) = MediaStore::query(&store, &settled(false)).await.unwrap();
    assert_eq!(ids(items), [3], "unrestricted listing keeps it");
    MediaStore::mark_seen(&store, 3, 7, 1_700_000_000, 1024)
        .await
        .unwrap();

    // extras_only keeps only the extras it is given.
    let mut q = MediaQuery::default();
    q.filters.ids = vec![1, 2, 3, 4];
    q.filters.ids_present = true;
    q.filters.extras_only = true;
    let (items, _) = MediaStore::query(&store, &q).await.unwrap();
    assert_eq!(ids(items), [3, 4], "extras_only");

    // extras_settled leaves out any video marked to be read again (an
    // ordinary film moved into an extras folder reads as a film until its
    // re-probe), and keeps a row no scan has seen and a marked non-video.
    let mut marked_film = media_item(20, "Marked film");
    marked_film.kind = MediaKind::Movie;
    marked_film.path = "/media/Settled/Marked.mkv".into();
    let mut unseen_film = media_item(21, "Unseen film");
    unseen_film.kind = MediaKind::Movie;
    unseen_film.path = "/media/Settled/Unseen.mkv".into();
    let mut marked_song = media_item(22, "Marked song");
    marked_song.kind = MediaKind::Audio;
    marked_song.path = "/media/Settled/Marked.flac".into();
    for row in [marked_film, unseen_film, marked_song] {
        MediaStore::put(&store, row).await.unwrap();
    }
    for id in [20, 22] {
        MediaStore::mark_seen(&store, id, 8, 1_700_000_000, 1024)
            .await
            .unwrap();
        MediaStore::mark_for_reprobe(&store, id, 9).await.unwrap();
    }
    let mut q = MediaQuery::default();
    q.filters.ids = vec![20, 21, 22];
    q.filters.ids_present = true;
    q.filters.extras_settled = true;
    let (items, _) = MediaStore::query(&store, &q).await.unwrap();
    assert_eq!(ids(items), [21, 22], "a marked video is left out");
    MediaStore::mark_seen(&store, 20, 10, 1_700_000_000, 1024)
        .await
        .unwrap();
    let (items, _) = MediaStore::query(&store, &q).await.unwrap();
    assert_eq!(ids(items), [20, 21, 22], "read again: back");

    // V1607: a mark guarded on the scan stamp it read loses to a scan that
    // saw the row since, though that scan changed none of the listed
    // columns; with the stamp unchanged it lands.
    let mut stamped = media_item(30, "Stamped");
    stamped.kind = MediaKind::Movie;
    stamped.path = "/media/Film EF/Trailers/Stamped.mkv".into();
    MediaStore::put(&store, stamped.clone()).await.unwrap();
    MediaStore::mark_seen(&store, 30, 11, 1_700_000_000, 1024)
        .await
        .unwrap();
    let to_extra = pharos_core::ExtraOf {
        kind: pharos_core::ExtraKind::Trailer,
        owner_folder: "/media/Film EF".into(),
        owner_stem: None,
    };
    let read =
        |state: pharos_core::ScanState| pharos_core::ListedRow::of(&stamped).with_seen(&state);
    let before = MediaStore::scan_state(&store, 30).await.unwrap().unwrap();
    MediaStore::mark_seen(&store, 30, 12, 1_700_000_000, 1024)
        .await
        .unwrap();
    assert!(
        !MediaStore::mark_extra(&store, 30, &read(before), "Stamped", &to_extra)
            .await
            .unwrap(),
        "a scan saw the row after the stamp was read"
    );
    assert_eq!(MediaStore::get(&store, 30).await.unwrap().extra, None);
    let now = MediaStore::scan_state(&store, 30).await.unwrap().unwrap();
    assert!(
        MediaStore::mark_extra(&store, 30, &read(now), "Stamped", &to_extra)
            .await
            .unwrap(),
        "the stamp as read"
    );
    assert_eq!(
        MediaStore::get(&store, 30).await.unwrap().extra,
        Some(to_extra)
    );

    // (g) V1607: the start-up backfill's guarded mark writes only what makes
    // a row an extra, keeps a scan's newer write, and lands only on the row
    // it read.
    let mut special = media_item(5, "Raw bloopers name");
    special.kind = MediaKind::Episode;
    special.path = "/media/Show CD/Extras/Bloopers.mkv".into();
    special.series = Some(SeriesInfo {
        series_name: "Show CD".into(),
        season_number: Some(0),
        episode_number: None,
        series_folder: Some("/media/Show CD".into()),
        series_year: None,
        series_key: None,
    });
    MediaStore::put(&store, special.clone()).await.unwrap();
    // A scan rewrote the row after the backfill listed it.
    let mut newer = special.clone();
    newer.probe.duration_ms = Some(2_000);
    MediaStore::put(&store, newer).await.unwrap();
    let mark = pharos_core::ExtraOf {
        kind: pharos_core::ExtraKind::Other,
        owner_folder: "/media/Show CD".into(),
        owner_stem: None,
    };
    let listed = pharos_core::ListedRow::of(&MediaStore::get(&store, 5).await.unwrap());
    assert!(
        MediaStore::mark_extra(&store, 5, &listed, "Bloopers", &mark)
            .await
            .unwrap()
    );
    let got = MediaStore::get(&store, 5).await.unwrap();
    assert_eq!(got.kind, MediaKind::Movie);
    assert_eq!(got.series, None);
    assert_eq!(got.title, "Bloopers");
    assert_eq!(got.extra.as_ref(), Some(&mark));
    assert_eq!(
        got.probe.duration_ms,
        Some(2_000),
        "the scan's write stands"
    );
    assert!(
        !MediaStore::mark_extra(&store, 5, &listed, "Bloopers", &mark)
            .await
            .unwrap(),
        "a repeat is a no-op: the row is no longer what was read"
    );
    // A scan wrote another classification after the listing: the listing's
    // (stale) one does not overwrite it.
    let trailer = pharos_core::ExtraOf {
        kind: pharos_core::ExtraKind::Trailer,
        ..mark.clone()
    };
    let as_marked = pharos_core::ListedRow::of(&got);
    let mut rescanned = got.clone();
    rescanned.extra = Some(trailer.clone());
    MediaStore::put(&store, rescanned).await.unwrap();
    let featurette = pharos_core::ExtraOf {
        kind: pharos_core::ExtraKind::Featurette,
        ..mark.clone()
    };
    assert!(
        !MediaStore::mark_extra(&store, 5, &as_marked, "Bloopers", &featurette)
            .await
            .unwrap(),
        "a newer classification stands"
    );
    assert_eq!(
        MediaStore::get(&store, 5).await.unwrap().extra,
        Some(trailer.clone())
    );
    // A metadata refresh retitled the row after the listing: its title
    // stands.
    let as_rescanned = pharos_core::ListedRow::of(&MediaStore::get(&store, 5).await.unwrap());
    let mut retitled = MediaStore::get(&store, 5).await.unwrap();
    retitled.title = "Bloopers reel".into();
    MediaStore::put(&store, retitled).await.unwrap();
    assert!(
        !MediaStore::mark_extra(&store, 5, &as_rescanned, "Bloopers", &featurette)
            .await
            .unwrap(),
        "a newer title stands"
    );
    let got = MediaStore::get(&store, 5).await.unwrap();
    assert_eq!(got.title, "Bloopers reel");
    assert_eq!(got.extra, Some(trailer.clone()));
    let moved = pharos_core::ListedRow {
        path: "/media/Show CD/Extras/Old name.mkv".into(),
        ..pharos_core::ListedRow::of(&got)
    };
    assert!(
        !MediaStore::mark_extra(&store, 5, &moved, "Old name", &mark)
            .await
            .unwrap(),
        "a row moved since is left alone"
    );
    assert_eq!(
        MediaStore::get(&store, 5).await.unwrap().extra,
        Some(trailer.clone())
    );
    assert!(
        !MediaStore::mark_extra(&store, 77, &listed, "Bloopers", &mark)
            .await
            .unwrap(),
        "a row deleted since is not brought back"
    );
    assert!(MediaStore::get(&store, 77).await.is_err());

    // (h) V1607: a row whose classification could not be finished is kept
    // seen and read again next pass, though its signature is unchanged.
    MediaStore::mark_seen(&store, 5, 41, 1_000, 10)
        .await
        .unwrap();
    let before = MediaStore::scan_state(&store, 5).await.unwrap().unwrap();
    assert_ne!(before.probe_schema_version, 0);
    assert!(MediaStore::mark_for_reprobe(&store, 5, 42).await.unwrap());
    let after = MediaStore::scan_state(&store, 5).await.unwrap().unwrap();
    assert_eq!(after.last_seen_scan_id, 42, "seen, so the sweep keeps it");
    assert_eq!(
        (after.file_mtime, after.file_size),
        (1_000, 10),
        "signature kept"
    );
    assert_eq!(after.probe_schema_version, 0, "read again next pass");
    assert!(!MediaStore::mark_for_reprobe(&store, 77, 42).await.unwrap());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_extras_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_extras_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_extras_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_extras_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "extras").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_extras_conformance(p).await;
}

/// 045 (ADR-0128): reader passwords round-trip, list only their owner's live
/// rows, refuse a taken id, revoke once, and prune only old revoked rows.
async fn run_reader_password_conformance<S>(store: S)
where
    S: pharos_core::UserStore + pharos_core::ReaderPasswordStore + Send + Sync,
{
    use pharos_core::{ReaderPasswordId, ReaderPasswordRecord};
    let owner = user_record("kobo-owner");
    let uid = owner.id;
    UserStore::create(&store, owner).await.unwrap();
    let other = user_record("someone-else");
    let other_id = other.id;
    UserStore::create(&store, other).await.unwrap();
    let id = |s: &str| ReaderPasswordId::parse(s).unwrap();
    let record = |rid: &str, user, created_at| ReaderPasswordRecord {
        id: id(rid),
        user,
        label: format!("label {rid}"),
        hash: SecretString::new(format!("$argon2id$hash-of-{rid}")),
        created_at,
        last_used_at: None,
        revoked_at: None,
    };

    assert!(store
        .create_reader_password(record("abcdef", uid, 100))
        .await
        .unwrap());
    assert!(store
        .create_reader_password(record("bcdefg", uid, 200))
        .await
        .unwrap());
    assert!(store
        .create_reader_password(record("cdefgh", other_id, 150))
        .await
        .unwrap());
    assert!(
        !store
            .create_reader_password(record("abcdef", other_id, 300))
            .await
            .unwrap(),
        "a taken id is refused, not overwritten"
    );

    let listed = store.reader_passwords_for(uid).await.unwrap();
    let ids: Vec<&str> = listed.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["bcdefg", "abcdef"], "newest first, owner's rows only");
    assert_eq!(listed[1].label, "label abcdef");

    let got = store.reader_password(&id("abcdef")).await.unwrap().unwrap();
    assert_eq!(got.user, uid);
    assert_eq!(got.hash.expose(), "$argon2id$hash-of-abcdef");
    assert_eq!(got.revoked_at, None);
    assert!(store
        .reader_password(&id("zzzzzz"))
        .await
        .unwrap()
        .is_none());

    store
        .touch_reader_password(&id("abcdef"), 500)
        .await
        .unwrap();
    let got = store.reader_password(&id("abcdef")).await.unwrap().unwrap();
    assert_eq!(got.last_used_at, Some(500));

    assert!(
        !store
            .revoke_reader_password(other_id, &id("abcdef"), 600)
            .await
            .unwrap(),
        "another user cannot revoke it"
    );
    assert!(store
        .revoke_reader_password(uid, &id("abcdef"), 600)
        .await
        .unwrap());
    assert!(
        !store
            .revoke_reader_password(uid, &id("abcdef"), 700)
            .await
            .unwrap(),
        "revoking twice changes nothing"
    );
    let got = store.reader_password(&id("abcdef")).await.unwrap().unwrap();
    assert_eq!(
        got.revoked_at,
        Some(600),
        "the first revocation's time stands"
    );
    let ids: Vec<String> = store
        .reader_passwords_for(uid)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.id.to_string())
        .collect();
    assert_eq!(ids, ["bcdefg"], "a revoked password is not listed");

    assert_eq!(
        store
            .prune_revoked_reader_passwords(uid, 600)
            .await
            .unwrap(),
        0,
        "revoked at the cutoff is kept"
    );
    assert_eq!(
        store
            .prune_revoked_reader_passwords(uid, 601)
            .await
            .unwrap(),
        1
    );
    assert!(store
        .reader_password(&id("abcdef"))
        .await
        .unwrap()
        .is_none());
    assert!(
        store
            .reader_password(&id("bcdefg"))
            .await
            .unwrap()
            .is_some(),
        "a live password is never pruned"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_course_rows_are_never_asked_to_match() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_course_rows_are_never_asked_to_match(s).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_reader_password_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_reader_password_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_course_rows_are_never_asked_to_match() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_course_rows_are_never_asked_to_match: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "course_rows").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_course_rows_are_never_asked_to_match(p).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_reader_password_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_reader_password_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "reader_password").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_reader_password_conformance(p).await;
}

/// V1603 (B1590 review): `UserStore::update_policy` is one atomic
/// read-modify-write. Sequentially: a patch changes only what it touches, a
/// patch's `Err` rolls back, a missing user is `UserNotFound`. Concurrently:
/// two patches of different fields and the lockout's `disable_user`, raced on
/// separate tasks, all survive, so a patch can never re-enable a locked
/// account. Disarm check: an `update_policy` that does `get` then
/// `set_policy` outside a transaction loses one of the three within a few
/// rounds.
async fn run_policy_update_conformance<S>(store: S)
where
    S: UserStore + Send + Sync + 'static,
{
    use pharos_core::AuthError;
    use std::sync::Arc;

    let user = user_record("policy-patch-user");
    let uid = user.id;
    UserStore::create(&store, user).await.unwrap();
    UserStore::set_policy(
        &store,
        uid,
        UserPolicy {
            max_parental_rating: Some(18),
            block_unrated_items: vec!["Movie".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Two patches of different fields: both survive.
    let after = UserStore::update_policy(&store, uid, FailedLogins::Keep, |mut p, _| {
        p.max_parental_rating = Some(10);
        Ok::<_, AuthError>(p)
    })
    .await
    .unwrap();
    assert_eq!(
        after.max_parental_rating,
        Some(10),
        "returns what it stored"
    );
    UserStore::update_policy(&store, uid, FailedLogins::Keep, |mut p, _| {
        p.block_unrated_items.clear();
        Ok::<_, AuthError>(p)
    })
    .await
    .unwrap();
    let p = UserStore::get(&store, uid).await.unwrap().policy;
    assert_eq!(p.max_parental_rating, Some(10));
    assert!(p.block_unrated_items.is_empty());

    // A patch after a disable sees, and keeps, the disabled flag.
    UserStore::disable_user(&store, uid).await.unwrap();
    UserStore::update_policy(&store, uid, FailedLogins::Keep, |mut p, _| {
        p.max_parental_rating = Some(7);
        Ok::<_, AuthError>(p)
    })
    .await
    .unwrap();
    let p = UserStore::get(&store, uid).await.unwrap().policy;
    assert!(
        p.is_disabled,
        "a patch not touching the flag keeps the lockout"
    );
    assert_eq!(p.max_parental_rating, Some(7));

    // An Err from the patch writes nothing and comes back unchanged.
    let refused = UserStore::update_policy(&store, uid, FailedLogins::Keep, |mut p, _| {
        p.max_parental_rating = Some(1);
        Err::<UserPolicy, _>(AuthError::Backend("refused".into()))
    })
    .await;
    assert!(matches!(refused, Err(AuthError::Backend(r)) if r == "refused"));
    assert_eq!(
        UserStore::get(&store, uid)
            .await
            .unwrap()
            .policy
            .max_parental_rating,
        Some(7),
        "a refused patch is rolled back"
    );
    assert!(matches!(
        UserStore::update_policy(&store, UserId::new(), FailedLogins::Keep, |p, _| Ok::<
            _,
            AuthError,
        >(
            p
        ))
        .await,
        Err(AuthError::UserNotFound)
    ));

    // V577: `FailedLogins::Reset` zeroes the failed-login count in the same
    // write as the policy; `Keep` leaves it; a refused patch leaves both.
    UserStore::reset_failed_logins(&store, uid).await.unwrap();
    UserStore::record_failed_login(&store, uid).await.unwrap();
    UserStore::record_failed_login(&store, uid).await.unwrap();
    UserStore::update_policy(&store, uid, FailedLogins::Keep, |p, _| {
        Ok::<_, AuthError>(p)
    })
    .await
    .unwrap();
    assert_eq!(
        UserStore::record_failed_login(&store, uid).await.unwrap(),
        3,
        "Keep leaves the count"
    );
    let refused = UserStore::update_policy(&store, uid, FailedLogins::Reset, |mut p, _| {
        p.is_disabled = false;
        Err::<UserPolicy, _>(AuthError::Backend("refused".into()))
    })
    .await;
    assert!(refused.is_err());
    assert!(
        UserStore::get(&store, uid)
            .await
            .unwrap()
            .policy
            .is_disabled
    );
    assert_eq!(
        UserStore::record_failed_login(&store, uid).await.unwrap(),
        4,
        "a refused re-enable keeps the count with the flag"
    );
    UserStore::update_policy(&store, uid, FailedLogins::Reset, |mut p, _| {
        p.is_disabled = false;
        Ok::<_, AuthError>(p)
    })
    .await
    .unwrap();
    assert!(
        !UserStore::get(&store, uid)
            .await
            .unwrap()
            .policy
            .is_disabled
    );
    assert_eq!(
        UserStore::record_failed_login(&store, uid).await.unwrap(),
        1,
        "a re-enable with Reset commits the clean count with the flag"
    );
    UserStore::reset_failed_logins(&store, uid).await.unwrap();

    // Raced: patch A, patch B and the lockout on separate tasks.
    let store = Arc::new(store);
    for round in 0..25 {
        let base = UserPolicy {
            max_parental_rating: Some(18),
            block_unrated_items: vec!["Movie".into()],
            ..Default::default()
        };
        UserStore::set_policy(&*store, uid, base).await.unwrap();
        let a = tokio::spawn({
            let s = Arc::clone(&store);
            async move {
                UserStore::update_policy(&*s, uid, FailedLogins::Keep, |mut p, _| {
                    p.max_parental_rating = Some(10);
                    Ok::<_, AuthError>(p)
                })
                .await
            }
        });
        let b = tokio::spawn({
            let s = Arc::clone(&store);
            async move {
                UserStore::update_policy(&*s, uid, FailedLogins::Keep, |mut p, _| {
                    p.block_unrated_items.clear();
                    Ok::<_, AuthError>(p)
                })
                .await
            }
        });
        let lock = tokio::spawn({
            let s = Arc::clone(&store);
            async move { UserStore::disable_user(&*s, uid).await }
        });
        a.await.unwrap().unwrap();
        b.await.unwrap().unwrap();
        lock.await.unwrap().unwrap();
        let p = UserStore::get(&*store, uid).await.unwrap().policy;
        assert_eq!(
            p.max_parental_rating,
            Some(10),
            "round {round}: patch A lost"
        );
        assert!(
            p.block_unrated_items.is_empty(),
            "round {round}: patch B lost"
        );
        assert!(p.is_disabled, "round {round}: a patch undid the lockout");
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_policy_update_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_policy_update_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_policy_update_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_policy_update_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "policy_update").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_policy_update_conformance(p).await;
}

/// V1603 (B1590 review): the [`pharos_core::AdminCensus`] that
/// `update_policy` and `delete_checked` hand their closure counts only
/// enabled admins other than the target, and is read under a lock every
/// guarded write takes, so two admins removing themselves or each other at
/// once cannot both see the other still there: with a last-admin check in
/// the closure, every round ends with one enabled admin. Raced as two
/// self-demotions, and as a demotion against a delete. Disarm check: on
/// postgres, dropping `lock_admins` (row locks only) lets both through
/// within a few rounds.
async fn run_last_admin_conformance<S>(store: S)
where
    S: UserStore + Send + Sync + 'static,
{
    use pharos_core::{AdminCensus, AuthError};
    use std::sync::Arc;

    fn admin() -> UserPolicy {
        UserPolicy {
            admin: true,
            ..Default::default()
        }
    }
    // The handler's rule: refuse taking away the last enabled admin.
    fn demote(p: UserPolicy, census: AdminCensus) -> Result<UserPolicy, AuthError> {
        if p.is_enabled_admin() && census.other_enabled_admins == 0 {
            return Err(AuthError::Conflict);
        }
        Ok(UserPolicy { admin: false, ..p })
    }

    let a = user_record("census-a");
    let b = user_record("census-b");
    let (a_id, b_id) = (a.id, b.id);
    UserStore::create(&store, a).await.unwrap();
    UserStore::create(&store, b).await.unwrap();
    let plain = user_record("census-plain");
    let plain_id = plain.id;
    UserStore::create(&store, plain).await.unwrap();

    // A disabled admin is not counted; neither is the target itself.
    UserStore::set_policy(&store, a_id, admin()).await.unwrap();
    UserStore::set_policy(
        &store,
        b_id,
        UserPolicy {
            is_disabled: true,
            ..admin()
        },
    )
    .await
    .unwrap();
    let mut seen = None;
    UserStore::update_policy(&store, a_id, FailedLogins::Keep, |p, c| {
        seen = Some(c);
        Ok::<_, AuthError>(p)
    })
    .await
    .unwrap();
    assert_eq!(
        seen,
        Some(AdminCensus {
            other_enabled_admins: 0
        })
    );
    let mut seen = None;
    UserStore::delete_checked(&store, plain_id, |_, c| {
        seen = Some(c);
        Err::<(), _>(AuthError::Conflict)
    })
    .await
    .unwrap_err();
    assert_eq!(
        seen,
        Some(AdminCensus {
            other_enabled_admins: 1
        })
    );
    assert!(
        UserStore::get(&store, plain_id).await.is_ok(),
        "a refused delete deletes nothing"
    );
    assert!(matches!(
        UserStore::delete_checked(&store, UserId::new(), |_, _| Ok::<_, AuthError>(())).await,
        Err(AuthError::UserNotFound)
    ));

    let store = Arc::new(store);
    for round in 0..25 {
        UserStore::set_policy(&*store, a_id, admin()).await.unwrap();
        UserStore::set_policy(&*store, b_id, admin()).await.unwrap();
        let first = tokio::spawn({
            let s = Arc::clone(&store);
            async move {
                UserStore::update_policy(&*s, a_id, FailedLogins::Keep, demote)
                    .await
                    .is_ok()
            }
        });
        let second = tokio::spawn({
            let s = Arc::clone(&store);
            async move {
                if round % 2 == 0 {
                    UserStore::update_policy(&*s, b_id, FailedLogins::Keep, demote)
                        .await
                        .is_ok()
                } else {
                    UserStore::delete_checked(&*s, b_id, |p, c| demote(p.clone(), c).map(|_| ()))
                        .await
                        .is_ok()
                }
            }
        });
        let won = [first.await.unwrap(), second.await.unwrap()];
        let left = UserStore::list(&*store)
            .await
            .unwrap()
            .iter()
            .filter(|u| u.policy.is_enabled_admin())
            .count();
        assert_eq!(left, 1, "round {round}: {won:?} left {left} enabled admins");
        if round % 2 == 1 && won[1] {
            // b was deleted: put it back for the next round.
            let mut again = user_record("census-b");
            again.id = b_id;
            UserStore::create(&*store, again).await.unwrap();
        }
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_last_admin_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_last_admin_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_last_admin_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_last_admin_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "last_admin").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_last_admin_conformance(p).await;
}

/// V1603 / V577 (B1590 review of #1617): the lockout's `disable_user` takes
/// the admin lock every guarded write takes, so it cannot commit between a
/// demotion's census read and its commit: held by another transaction, it
/// waits, and lands once that commits. (SQLite gets this from its database
/// write lock.) Disarm check: a `disable_user` that is a bare UPDATE on the
/// pool returns while the lock is held.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_disable_user_waits_for_the_admin_lock() {
    use std::sync::Arc;
    use std::time::Duration;
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!(
            "SKIP postgres_disable_user_waits_for_the_admin_lock: PHAROS_TEST_POSTGRES_URL unset"
        );
        return;
    };
    let url = fresh_postgres_url(&url, "disable_lock").await;
    let store = Arc::new(
        pharos_store_sqlx::postgres::PostgresStore::connect(&url)
            .await
            .expect("connect postgres"),
    );
    let user = user_record("lock-me");
    let uid = user.id;
    UserStore::create(&*store, user).await.unwrap();

    let mut held = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(pharos_store_sqlx::postgres::ADMIN_LOCK_KEY)
        .execute(&mut *held)
        .await
        .unwrap();
    let lockout = tokio::spawn({
        let s = Arc::clone(&store);
        async move { UserStore::disable_user(&*s, uid).await }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !lockout.is_finished(),
        "disable_user committed while another write held the admin lock"
    );
    assert!(
        !UserStore::get(&*store, uid)
            .await
            .unwrap()
            .policy
            .is_disabled
    );
    held.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), lockout)
        .await
        .expect("disable_user lands once the lock is released")
        .unwrap()
        .unwrap();
    assert!(
        UserStore::get(&*store, uid)
            .await
            .unwrap()
            .policy
            .is_disabled
    );
}

/// V1588 — a book's author is searched by its full Unicode fold, not
/// SQLite's ASCII `LOWER()`: an author stored with a capital accented
/// letter is found by the lowercase word. A book from before migration 0087
/// (no fold yet) is found again once the startup backfill has filled it.
async fn run_author_fold_conformance<S, B, F>(store: S, exec: RawExec, backfill: B)
where
    S: MediaStore,
    B: Fn() -> F,
    F: std::future::Future<Output = u64>,
{
    let mut book = media_item(9301, "Synthetic Volume");
    book.kind = MediaKind::Book;
    book.path = "/media/conformance/books/synthetic-volume.epub".into();
    book.book = Some(pharos_core::BookMeta {
        format: pharos_core::BookFormat::Epub,
        author: Some("Émile Ödegaard".into()),
        ..Default::default()
    });
    MediaStore::put(&store, book).await.unwrap();
    let search = |term: &str| MediaQuery {
        kinds: vec![MediaKind::Book],
        search_term: Some(term.into()),
        ..Default::default()
    };
    for term in ["émile", "ödegaard", "ÉMILE", "emile ödegaard"] {
        let (found, _) = MediaStore::query(&store, &search(term)).await.unwrap();
        let want = usize::from(term != "emile ödegaard");
        assert_eq!(found.len(), want, "search {term:?} found {found:?}");
    }
    // A row from before 0087 has no fold until the backfill fills it.
    exec("UPDATE media_items SET book_author_fold = NULL".into()).await;
    assert_eq!(backfill().await, 1);
    assert_eq!(backfill().await, 0, "the backfill is idempotent");
    let (found, _) = MediaStore::query(&store, &search("ödegaard"))
        .await
        .unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
}

/// 051 FR-902 (ADR-0173): guest passes round-trip; the redeem and the revoke
/// each take once; failures count up; the minting count is by minter and
/// time; a revoked pass leaves the group's list; a live redeemed guest token
/// counts as one of its minter's sessions; deleting the minter takes the
/// passes with it.
async fn run_guest_pass_conformance<S>(store: S)
where
    S: pharos_core::UserStore + pharos_core::GuestPassStore + TokenStore + Send + Sync,
{
    use pharos_core::{GuestPassId, GuestPassRecord, TokenId, TokenScope};
    let minter = user_record("pass-minter");
    let uid = minter.id;
    UserStore::create(&store, minter).await.unwrap();
    let other = user_record("pass-other");
    let other_id = other.id;
    UserStore::create(&store, other).await.unwrap();
    let record = |id: GuestPassId, group: &str, minter, created_at| GuestPassRecord {
        id,
        group_id: group.into(),
        minter,
        secret_hash: format!("hash-{id}"),
        name: "Sam".into(),
        created_at,
        expires_at: created_at + 100,
        redeemed_at: None,
        device_id: None,
        failed_attempts: 0,
        revoked_at: None,
        revoke_cause: None,
        root_token: "root".into(),
    };
    let (a, b, c) = (GuestPassId::new(), GuestPassId::new(), GuestPassId::new());
    store
        .insert_guest_pass(record(a, "g1", uid, 100))
        .await
        .unwrap();
    store
        .insert_guest_pass(record(b, "g1", uid, 200))
        .await
        .unwrap();
    store
        .insert_guest_pass(record(c, "g2", other_id, 150))
        .await
        .unwrap();

    let got = store.guest_pass(a).await.unwrap().unwrap();
    assert_eq!(got, record(a, "g1", uid, 100));
    assert!(store
        .guest_pass(GuestPassId::new())
        .await
        .unwrap()
        .is_none());

    let listed: Vec<_> = store
        .guest_passes_for_group("g1")
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(listed, [a, b], "the group's passes, oldest first");
    assert_eq!(store.unrevoked_guest_passes().await.unwrap().len(), 3);

    assert_eq!(
        store.count_guest_passes_minted_since(uid, 0).await.unwrap(),
        2
    );
    assert_eq!(
        store
            .count_guest_passes_minted_since(uid, 150)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .count_guest_passes_minted_since(other_id, 0)
            .await
            .unwrap(),
        1
    );

    assert_eq!(store.record_guest_pass_failure(a).await.unwrap(), Some(1));
    assert_eq!(store.record_guest_pass_failure(a).await.unwrap(), Some(2));
    assert_eq!(
        store
            .record_guest_pass_failure(GuestPassId::new())
            .await
            .unwrap(),
        None
    );

    assert!(store.redeem_guest_pass(a, 300, "dev-a").await.unwrap());
    assert!(
        !store.redeem_guest_pass(a, 301, "dev-b").await.unwrap(),
        "one redemption per pass"
    );
    let got = store.guest_pass(a).await.unwrap().unwrap();
    assert_eq!(got.redeemed_at, Some(300));
    assert_eq!(got.device_id.as_deref(), Some("dev-a"));
    assert_eq!(got.failed_attempts, 2);

    assert!(store.revoke_guest_pass(b, 400, "revoked").await.unwrap());
    assert!(!store.revoke_guest_pass(b, 500, "expired").await.unwrap());
    let got = store.guest_pass(b).await.unwrap().unwrap();
    assert_eq!(
        (got.revoked_at, got.revoke_cause.as_deref()),
        (Some(400), Some("revoked"))
    );
    assert!(
        !store.redeem_guest_pass(b, 600, "dev").await.unwrap(),
        "a revoked pass cannot be redeemed"
    );
    let listed: Vec<_> = store
        .guest_passes_for_group("g1")
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(listed, [a]);

    // A live guest token, the child of its pass's root, is one of the
    // minter's sessions; the root alone is not (ADR-0173 T8).
    let guest = TokenScope::Guest { pass: a };
    let root = store
        .issue_with_ttl(uid, "pharos-guestpass-root", 3600, guest)
        .await
        .unwrap();
    assert_eq!(
        store
            .count_sessions_excluding_device(uid, "x")
            .await
            .unwrap(),
        0,
        "the root token is no session"
    );
    let child = store
        .issue_child_with_ttl(uid, "pharos-guest-a", 3600, guest, &root.id)
        .await
        .unwrap();
    assert_eq!(
        store
            .count_sessions_excluding_device(uid, "x")
            .await
            .unwrap(),
        1
    );
    let resolved = store.resolve_scoped(child.secret.0.expose()).await.unwrap();
    assert_eq!((resolved.user, resolved.scope), (uid, guest));
    store
        .revoke_by_id(&TokenId(root.id.0.clone()))
        .await
        .unwrap();
    assert!(
        store.resolve_scoped(child.secret.0.expose()).await.is_err(),
        "revoking the root ends the guest token"
    );

    assert_eq!(store.prune_guest_passes(120).await.unwrap(), 1);
    assert!(store.guest_pass(a).await.unwrap().is_none());

    UserStore::delete(&store, other_id).await.unwrap();
    assert!(
        store.guest_pass(c).await.unwrap().is_none(),
        "a deleted minter's passes go with them"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_author_fold_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect_without_backfill("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    let (pool, again) = (s.pool().clone(), s.clone());
    run_author_fold_conformance(
        s,
        Box::new(move |sql| {
            let pool = pool.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        }),
        || {
            let s = again.clone();
            async move { s.backfill_author_folds().await.unwrap() }
        },
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_guest_pass_conformance() {
    let s = pharos_store_sqlx::sqlite::SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    run_guest_pass_conformance(s).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_author_fold_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_author_fold_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "author_fold").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect_without_backfill(&url)
        .await
        .expect("connect postgres");
    let (pool, again) = (p.pool().clone(), p.clone());
    run_author_fold_conformance(
        p,
        Box::new(move |sql| {
            let pool = pool.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        }),
        || {
            let p = again.clone();
            async move { p.backfill_author_folds().await.unwrap() }
        },
    )
    .await;
}

/// Items a copy folds into carrying its place, as the scanner passes them.
fn carry(into: &[MediaId]) -> Vec<(MediaId, FoldResume)> {
    into.iter().map(|&i| (i, FoldResume::Carry)).collect()
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_guest_pass_conformance() {
    let Ok(url) = std::env::var("PHAROS_TEST_POSTGRES_URL") else {
        eprintln!("SKIP postgres_guest_pass_conformance: PHAROS_TEST_POSTGRES_URL unset");
        return;
    };
    let url = fresh_postgres_url(&url, "guest_pass").await;
    let p = pharos_store_sqlx::postgres::PostgresStore::connect(&url)
        .await
        .expect("connect postgres");
    run_guest_pass_conformance(p).await;
}
