# ADR-0160: The TV app installs and updates through a Google Play test track

- **Status:** Accepted
- **Date:** 2026-12-02T07:23:26Z
- **Deciders:** Alison (chose "Google Play test track", 2026-12-02T07:23Z)
- **Supersedes:** ADR-0153 in part (how the TV app is installed)

## Context

ADR-0153 publishes the TV APK as a GitHub Release and tells people to
install it with the Downloader app. Google removed Downloader from the Play
Store on Android TV and Google TV devices in September 2026 after a
copyright takedown, so a TV that does not already have it has no store
route to an APK. Obtainium works on a TV but is itself an APK to sideload.

The owner wants one mechanism that does the first install and every update,
on any Android TV, without sideloading tools.

Three routes were weighed:

1. A Google Play test track. The TV's own Play Store installs and updates
   the app.
2. An updater inside the app, plus a one-off bootstrap (a browser app from
   the TV's store and a short link). An app cannot do its own first
   install, so this is two mechanisms.
3. The phone app installs the TV app over network adb. Each TV needs
   developer mode, and the person needs an Android phone.

Google is also requiring developer verification for apps installed outside
Play on certified devices. Enforcement started in four countries in
September 2026 and is due worldwide in 2027. Routes 2 and 3 would likely
need that verification too.

## Decision

We will publish the TV app (`com.alisonjenkins.pharos.tv`) to a Google Play
test track. Every TV installs it from Play and Play keeps it updated.

- The `android apps` workflow builds an Android App Bundle (AAB) beside the
  APK, from the same build, and uploads it to the Play track named by the
  repository variable `PHAROS_PLAY_TRACK` (default `internal`). It skips the
  upload while the Play service account secret is unset.
- Play App Signing uses the existing Pharos key as the app signing key, so
  Play builds update over installed GitHub Release builds and the reverse.
- The TV app targets the API level Play requires for new apps and updates
  (36), and its arm64 library is linked for 16 KB pages.
- The GitHub Release APK stays, for adb installs and Obtainium.
- The app does not update itself. Play's policy forbids an app on Play
  from updating outside Play.

## Consequences

- One route for first install and updates on every Android TV with Play.
- The owner needs a Play developer account (one-off fee, identity check)
  and adds each person to the test track's tester list. An internal track
  holds up to 100 testers; a closed or open track holds more.
- Testers cannot find the app by searching Play. They join through the
  track's opt-in link once, signed in with the Google account on the TV.
- Play requires the first bundle of a new app to be uploaded in the Play
  Console by hand. The workflow uploads every later one.
- The `targetSdk` rise from 34 to 36 changes platform behaviour on Android
  15 and 16 TVs (edge-to-edge windows, for one). It must be checked on a TV
  before it ships.
- Not verified when this was written: whether Play holds test-track TV apps
  to its Android TV quality review.
- TVs without Google Play (Fire TV, for one) still need the APK.
