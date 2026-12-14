# Pharos phone and TV apps

The Android TV app installs and updates from Google Play, as a test app
(ADR-0160). Both apps are also published as GitHub Releases on this repo,
tagged `apps-v<date>`. Each release holds two files:

| File | For |
|---|---|
| `pharos-phone-<version>.apk` | Android phones (64-bit, Android 8 or newer) |
| `pharos-tv-<version>.apk` | Android TV and Google TV boxes, 32-bit and 64-bit |

Both apps open on the Pharos server they were built for. Nobody types a
server address. Each person signs in with their own Pharos account.

- [Installing](#installing)
- [Publishing (server owner)](#publishing-server-owner)

## Installing

You need a Pharos account first. Ask the server owner for a user name and
password. There is no sign-up page.

### Phone: Obtainium

Obtainium installs apps from GitHub and tells you when an update is out.

1. Install Obtainium from
   [its GitHub releases](https://github.com/ImranR98/Obtainium/releases)
   (the `app-arm64-v8a-release.apk` file) or from F-Droid.
2. Open Obtainium and tap **Add app**.
3. In **App source URL**, enter `https://github.com/alisonjenkins/pharos`.
4. Open the additional options and set:
   - **Filter release titles by regular expression**: `^Pharos apps`
   - The APK filter, labelled **Filter links by regex**, **Filter APKs by
     regular expression** or **Filter APK links by regular expression**
     depending on the Obtainium version: `pharos-phone`. Leave the ZIP and
     tarball filters empty.
5. Tap **Add**, then **Install**.
6. Android asks to allow installs from Obtainium. Allow it, then go back
   and install again.
7. Open Pharos and sign in.

Updates appear in Obtainium's list. Tap **Update** to install one. Your
sign-in and downloads stay.

If Obtainium keeps offering the same version again, open the app's
settings in Obtainium and turn off **Version detection**.

### TV: Google Play

The TV app is a test app on Google Play. Play installs it and keeps it up
to date, on any Android TV or Google TV with the Play Store.

1. Send the server owner the Google account email your TV is signed in
   with. They add it to the testers list.
2. On a phone or computer, signed in with that same Google account, open
   the test link the server owner sends you and tap **Become a tester**.
3. On the same page, open the Play Store link. Pick your TV under
   **Install on more devices** and tap **Install**. The app cannot be found
   by searching the Play Store on the TV.
4. Open Pharos from the TV's apps row and sign in.

Play installs updates by itself, like any other app.

If your TV already has Pharos from a GitHub Release, Play can update it
in place: both are signed with the same key.

### TV without Google Play

Fire TV and other TVs without Play take the APK. Install it with adb from
a computer on the same network, after turning on network debugging in the
TV's developer options:

```sh
adb connect <tv-ip>:5555
adb -s <tv-ip>:5555 install -r pharos-tv-<version>.apk
```

Obtainium also works: follow the phone steps with `pharos-tv` in the APK
filter. Many TVs are 32-bit only: on those, install Obtainium's
`app-armeabi-v7a-release.apk` instead of the arm64 one. If the arm64 file
says "App not installed", use the 32-bit one.

### If an update will not install

Android installs an update only when it is signed with the same key as the
installed app. If you got an APK from somewhere other than these releases,
uninstall it once, then install from a release.

Uninstalling deletes the app's data. You will need to sign in again, and
anything you downloaded for offline use has to be downloaded again.

## Publishing (server owner)

The `android apps` workflow (`.github/workflows/android-apps.yml`) builds
both APKs on the self-hosted Nix runner, signs them, and publishes the
release. It runs:

- after each server release made by release-please, and
- by hand: Actions → **android apps** → **Run workflow**.

### One-time setup

The workflow signs with the same keystore you use for local builds
(`scripts/android-apk.sh`). Use that exact keystore. A new key breaks
updates on every device that has the app.

Set three repository secrets and one variable. From a checkout, with the
keystore and its password file at hand:

```sh
base64 -w0 path/to/pharos.keystore | gh secret set PHAROS_ANDROID_KEYSTORE_B64
gh secret set PHAROS_ANDROID_KEYSTORE_PASSWORD < path/to/password-file
gh secret set PHAROS_ANDROID_KEY_ALIAS --body 'your-key-alias'
```

The password file holds one password used for both the store and the key,
as the scripts expect.

Then record the key's certificate fingerprint. The workflow refuses to
publish an APK signed with any other key:

```sh
keytool -list -v -keystore path/to/pharos.keystore -alias your-key-alias \
  | sed -n 's/^.*SHA256: //p'
gh variable set PHAROS_ANDROID_CERT_SHA256 --body '<the fingerprint>'
```

Colons and letter case in the fingerprint do not matter.

### Google Play (TV app)

The `play` job uploads the TV bundle to a Play test track. Until the
secret below is set it skips the upload with a notice, and the GitHub
Release still ships. One-time setup:

1. Create a Google Play developer account at
   <https://play.google.com/console/signup>. Google charges a one-off fee
   and checks your identity.
2. In the Play Console, create an app named Pharos (an app, free).
3. Under **Test and release → App integrity**, choose your own app signing
   key: **Export and upload a key from Java keystore**. Follow the Console's
   PEPK steps with the same keystore and alias as above. Do not let Google
   generate a key: a different key would stop Play from updating TVs that
   installed a GitHub Release, and the reverse. Leave the separate upload
   key unset, so bundles signed with the Pharos key are accepted.
4. Under **Test and release → Advanced settings → Form factors**, add
   **Android TV**.
5. Under **Test and release → Testing → Internal testing**, create a
   testers list with each person's Google account email, and create a
   release. Play takes an app's first bundle only by hand: download the
   `android-tv-bundle-<version>` artifact from the latest **android apps**
   run and upload the `.aab` file from it. Roll the release out.
6. In Google Cloud, create a project, enable the **Google Play Android
   Developer API**, create a service account and download a JSON key for it.
7. In the Play Console, under **Users and permissions**, invite the service
   account's email. Give it access to the Pharos app with **Release apps to
   testing tracks**.
8. Store the key and, if you want a track other than `internal`, the track:

   ```sh
   gh secret set PHAROS_PLAY_SERVICE_ACCOUNT_JSON < path/to/service-account.json
   gh variable set PHAROS_PLAY_TRACK --body internal
   ```

9. Copy the test's opt-in link from the internal testing page and send it
   to the people on the testers list.

From then on every run uploads its bundle and moves the track to it. The
job logs `event=play_upload status=published` with the versionCode, or
Play's own error message when Play refuses the bundle.

An internal test holds up to 100 testers. For more, use a closed test
track and set `PHAROS_PLAY_TRACK` to its name.

Changing `PHAROS_PLAY_TRACK` moves only later uploads, not testers.
Someone who joined the internal test keeps getting internal builds until
they leave it. Add them to the closed track's testers, send them its
opt-in link, and have each one leave the internal test and join the
closed one.

### Versions

Each run takes one moment in UTC, the time the run started. A re-run keeps
it, so it updates the same release:

- `versionCode` is the minutes since 2026-01-01 UTC, the scripts' default,
  so a newer build installs as an upgrade over an older one.
- `versionName` and the tag are the same moment as `YYYY.MM.DD.HHMM`.

The code is the minute the run started, not the minute it finished. A local
build made while a CI run is still going can get a higher code. A device that
installs it may then refuse that CI release as a downgrade, and takes the next
one instead.

Local sideloads use the same default `versionCode`. Do not set
`PHAROS_ANDROID_VERSION_CODE` to a small number, or a device that has a
release build will refuse the sideload as a downgrade.
