# Pharos for Kobo

A Pharos client for Kobo readers (tested target: Libra Colour), built as a
[Cobalt](https://github.com/BandarLabs/Cobalt) app. Decision: ADR-0136.
Spec: `specs/047-kobo-app/`.

What it does today: signs in with Quick Connect (a code to approve in the
Pharos web UI), shows a home screen with a section for each kind of library
you can see (Music, Audiobooks, Books), and shows albums and audiobooks as a
grid of covers. An album opens on its cover, artist, year and length above
its tracks. An audiobook shows the first lines of its description under
that; when there is more, **About** in the top bar opens the whole text on
pages of its own. Playing a track sends it to Bluetooth headphones through Cobalt's
player, which shows the same cover, and tells Pharos where you are. The
album then plays through: while a track plays, the next one is fetched and,
once fetched, follows it with no gap (ADR 0162); one not fetched in time
starts the old way, after a short gap. Books is
a placeholder: reading ebooks on the Kobo is not built yet.

The home screen starts with what you were last doing, as the other Pharos
apps do. **Continue listening** shows the albums and audiobooks you stopped
part-way through, on this reader or any other device, newest first, one
tile each. **Continue reading** shows the books you have opened on this
reader, the last one read first. The libraries follow.

As on every Pharos home screen, a tap opens the page and a hold carries on.
Tap an album for its page, which has a **Resume track N at m:ss** button;
hold it to play from where you left off at once. Tap a book for its detail
page and **Read**; hold it to open the book where you stopped. Back, or
closing the book, returns home. A row holds one line of tiles, and when the
panel has no room for both rows above the libraries, Continue reading is
left out first.

Covers are fetched for the page on screen and the next one, two at a time,
and only that many are kept on the reader. Colour covers go to a colour
panel (such as the Libra Colour) and grey ones to the rest. A cover that
cannot be fetched leaves the tile's icon in its place.

It also reads books. Choose **Books** on the home screen for your Pharos
books as a grid of covers; a book that is on the reader carries a mark.
Tap one for its detail page: the cover, author and the start of its
description, with **Download** (or **Read** once it is on the
reader), **Remove download**, and **About this book** for the whole
description. Downloading shows its progress, and the reader remembers
where you stopped. Books come from Pharos's `/Items/{id}/Download`, with the same
sign-in as the music; the OPDS catalogue is not used because it needs an
e-reader password the app does not hold.

Readable: EPUB (also Kindle books, which Pharos serves as EPUB), plain text,
Markdown and HTML, up to 64 MB and 64 downloaded books. A PDF downloads as
its pages, drawn by Pharos to fit this reader's screen (in colour on a colour
panel), and opens in Cobalt's page viewer. Pages turn as in any book, and
**Reading** holds zoom, fit width, the page list and Go to page. Pages
are read off the card one at a time, with the next ones read ahead, so a long
PDF opens as quickly as a short one (ADR-0144). Comic books open the same
way: CBZ, CBT and CB7 download as their pages and read like a PDF. A CBR
does not open: its detail page says Pharos can't read it and that a CBZ copy
would, and nothing downloads.
The reader keeps where you stopped, and tells Pharos: when you turn pages
(at most once in 30 seconds) and always when you close the book, it sends
how far through you are, so Continue reading elsewhere and the Read filter
follow. The last page counts as finished. Without Wi-Fi the newest place of
each book is kept and sent when Pharos next answers, or when the app starts.
When you open a book that another device has read further, newer than your
last page here, a prompt asks "Another device reached 63%. Go there?" with
**Go** and **Stay**; nothing moves until you choose, and the same reading is
not offered again. Page books (PDF) are not reported yet.
Books no client can open, such as a Kindle book locked with DRM, are left
out of the grid altogether.

**Search** in the top bar of Books, Music or Audiobooks opens the reader's
keyboard: type part of a title or an author (or artist), and the grid shows
what Pharos found, a page at a time; Back shows the whole grid again. When the
reader is offline, only what is on it is searched, and a notice says so.

Bookmarks, highlights and notes made in a book are kept with your account:
opening a book and leaving it sends what was marked here and takes what was
marked elsewhere, and a mark deleted on one side goes from the other. The
marks on the reader belong to the account that made them: if another account
signs in on the same reader, it opens the book without them and syncs only
its own. A book downloaded before marks were kept with the account does not
say whose its marks are, so it opens without them for every account. Marks
made on the Kobo show in the web reader's Notes as "From the Kobo", without a
jump, since the two readers place text differently; the web reader's own
marks stay on the web. PDFs and comics keep their marks on the reader.

**Filter** above the grid narrows it as the web Books sheet does: sort by
Name, Published or Added; Unread, Reading or Read; one subject; and
**Downloaded only** for the books on this reader. **Show books** lists them
again; Back leaves the grid as it was. The top bar then says what is
showing, for example "Unread · History · 12". **A–Z** is offered in name
order only. Read state is Pharos's, and the places this Kobo sends count: a
book read to its end here counts as Read.

## Layout

| Path | What |
| --- | --- |
| `app/` | The app (crate `kobo-pharos`, AGPL-3.0-only). It builds only inside Cobalt's workspace, as `examples/pharos`; the Pharos workspace does not list it. |
| `cobalt.env` | The pinned Cobalt commit. |
| `cobalt.patch` | Adds the app to Cobalt's built-in apps and device package, and refuses official platform updates (they would remove the app). |
| `default.nix` | `nix build .#kobo` → `result/KoboRoot.tgz`. |
| `build.sh` | The same build without Nix, for working on the app. |

## Building

```sh
nix build .#kobo                     # the device package
kobo/build.sh                        # without Nix; see the script's header
kobo/build.sh --setup                # build, then install over USB
```

With no server named at build time, the Kobo asks for the address on first
start. To bake one in, set `PHAROS_KOBO_SERVER` (for `nix build`, add
`--impure` so the build can read it; the Nix package also takes a `server`
argument), or for `build.sh` put the address on the first line of
`~/.config/pharos/server`. No address is kept in the repository.

## Putting it on the Kobo

This installs Cobalt with Pharos built in, from this repository. Use these
steps rather than Cobalt's own installer, whose releases do not carry Pharos.

### Before you start

- **Kobo firmware 4.x.** Cobalt does not support firmware 5.x. Cobalt lists the
  Libra Colour as tested.
- **A charged Kobo.** The Kobo's own installer does nothing on a low battery,
  and does not say so.
- **A USB cable that carries data.** If the Kobo only charges and never offers
  to connect, try another cable.
- **Bluetooth headphones or a speaker.** The Libra Colour has no speaker or
  headphone socket.
- **What setup changes.** Cobalt and its apps go in the Kobo's book storage
  (`.adds/`). Setup also leaves an update archive that the Kobo's own
  firmware installs as root at the next start, and that writes outside book
  storage:
  - NickelMenu, the menu add-on that starts Cobalt
    (`/usr/local/Kobo/imageformats/libnm.so`).
  - The Kobo's SSH server turned on, with this computer's key as the only
    way in, so later installs can go over Wi-Fi. `--setup --no-ssh` leaves
    SSH off.

  It never touches the kernel, the bootloader or the partitions.

### 1. Build and install over USB

On a Linux machine with Nix, from the repository root:

```sh
nix shell nixpkgs#zig nixpkgs#rustup nixpkgs#gcc nixpkgs#mold --command kobo/build.sh --setup
```

`build.sh` builds Cobalt with the patch and the app, runs the app's tests,
then runs `kobo setup --source`, which installs that build and no official
release. The first build downloads Cobalt's Rust toolchain.

Setup waits for the reader:

1. Plug the Kobo in.
2. **Tap Connect on the Kobo's screen.** Until you do, it only charges.
3. Wait for the **KOBOeReader** drive to appear.

Setup shows the model, the firmware and what it will change, then asks before
writing. To see the changes without writing anything, run
`kobo/build.sh --setup --dry-run` instead. Anything after `--setup` goes to
`kobo setup`.

**If setup says `cobalt-launch.sh is not executable`:** the desktop mounted
the Kobo's FAT drive with `showexec`. That option marks only `.exe`, `.bat`
and `.com` files as runnable, so Cobalt's check of its launch script fails.
This comes from the computer's mount, not the Kobo. Mount the drive yourself
without `showexec`, then point setup at it:

```sh
udisksctl unmount -b /dev/sdX   # the KOBOeReader device, see lsblk
sudo mkdir -p /mnt/kobo
sudo mount -t vfat -o uid=$(id -u),gid=$(id -g),fmask=0022,dmask=0022,utf8,shortname=mixed,flush /dev/sdX /mnt/kobo
nix shell nixpkgs#zig nixpkgs#rustup nixpkgs#gcc nixpkgs#mold --command kobo/build.sh --setup --volume /mnt/kobo
sudo umount /mnt/kobo           # setup cannot eject a mount made with sudo
```

Unmounting by hand also skips setup's wait for Wi-Fi and SSH pairing. Once
the Kobo is back on Wi-Fi, run `kobo/.cobalt/target/debug/kobo pair`.

### 2. Let the Kobo restart

Follow what setup prints. Usually that is:

1. Once setup has ejected the Kobo, unplug the USB cable.
2. The Kobo restarts by itself: it shows its Updating screen, installs the
   archive and reboots. Do not restart it again yourself.
3. Join it to Wi-Fi if it is not already.

Restart it by hand (hold the power button until it turns off, then turn it
on) only if setup asks you to.

**Then leave it on the home screen for a minute.** The menu add-on turns
itself off if the reader restarts again straight away.

### 3. Open Pharos

1. Open the menu at the **bottom right** of the Kobo home screen and choose
   **Cobalt**.
2. Tap **Pharos** in the launcher.
3. The app shows a six-digit code. In the Pharos web UI, open **Quick
   Connect** and enter it. The Kobo then shows your libraries.

The Kobo stays signed in. It appears on the Pharos devices page as
"Pharos Kobo", and removing it there signs the Kobo out.

To leave Cobalt, choose **Kobo reader** in the launcher, or restart the Kobo.

### 4. Connect headphones

1. Turn Bluetooth on once from the Kobo home screen after each restart.
   Cobalt can only use the radio once the Kobo's own software has started it.
2. In Cobalt, open **Settings → Bluetooth**, scan, and connect to the
   headphones by name.
3. Play a track in Pharos.

### Updating

After the first install, send a newer build over Wi-Fi with no restart:

```sh
nix build .#kobo
kobo/.cobalt/target/debug/kobo deploy --device KOBO-IP --package result/KoboRoot.tgz
```

`KOBO-IP` is the Kobo's address on your Wi-Fi. Or run the USB install again. Cobalt's own update check refuses official
releases on this build, because they would remove Pharos.

### Removing it

With the Kobo plugged in and connected:

```sh
nix shell nixpkgs#zig nixpkgs#rustup nixpkgs#gcc nixpkgs#mold --command kobo/build.sh --setup --undo
```

This removes Cobalt and its menu entry, and turns SSH off again. It moves the
apps' data to `.adds/cobalt.recovery.N` on the Kobo first.

### If something goes wrong

- **No Cobalt entry after the restart.** The battery was probably too low.
  Charge the Kobo and restart it again.
- **No Cobalt entry after a Kobo firmware update.** Firmware updates remove
  the menu add-on. Run `kobo/build.sh --setup --menu` in the same
  `nix shell` as the install.
- **The screen looks wrong or stays blank.** Hold the power button to
  restart. You are back in the Kobo's own reader with nothing to undo.
- **`kobo pair` says the reader "did not answer as a Kobo".** Two causes have
  been seen on firmware 4.45:
  1. The computer does not know the Kobo's SSH host key yet, and pairing
     refuses unknown hosts. Log in once by hand
     (`ssh -i ~/.ssh/kobo_cobalt root@KOBO-IP`) and accept the key.
  2. The firmware's `/etc/ssh/initial_ssh_setup.sh` ignores the command SSH
     sends and always opens a shell, so every Cobalt command over Wi-Fi
     hangs. Back the script up, then add this line just before its
     `exec /bin/sh`:
     `[ -n "$SSH_ORIGINAL_COMMAND" ] && exec /bin/sh -c "$SSH_ORIGINAL_COMMAND"`.
     A firmware update puts the original back.
- **Root can still log in over SSH with a password.** Setup turns that off
  once the Kobo is back on Wi-Fi after its restart. If the Kobo was offline
  then, or you unmounted by hand, the step was skipped, and Cobalt has no
  command to rerun it on its own. Check with
  `ssh -o PubkeyAuthentication=no root@KOBO-IP`, which should be refused.

Cobalt's full guide: [docs/INSTALL.md](https://github.com/BandarLabs/Cobalt/blob/bfc6adcafc4b9020ceb18ae9d93326161b296305/docs/INSTALL.md).

## Running in the simulator

After `kobo/build.sh`, from `kobo/.cobalt/examples/pharos`:

```sh
PHAROS_KOBO_SERVER=https://your-pharos ../../target/debug/kobo dev
```

The simulator has no audio; sound needs the reader.

## Bumping Cobalt

1. Change `COBALT_REV` in `cobalt.env` and `rev` in `default.nix`.
2. Run `kobo/build.sh`; if the patch fails, fix it by hand in
   `kobo/.cobalt` and save it with
   `git -C kobo/.cobalt diff -- . ':!examples/pharos' > kobo/cobalt.patch`.
   The `Cargo.lock` hunk conflicts most often.
3. Put the new source hash in `default.nix` (Nix prints it).
