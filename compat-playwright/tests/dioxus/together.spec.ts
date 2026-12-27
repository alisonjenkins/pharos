import { test, expect, APIRequestContext, BrowserContext, Page } from "@playwright/test";
import { assertPausedAll, assertSeekConverged, waitUntilInSync } from "../lib/sync-oracle";
import {
  ClientEventCounts,
  clientEvents,
  delta,
  describe as line,
  errorEvents,
  settledClientEvents,
} from "../lib/client-events";
import {
  dropConnections,
  Member,
  OPTED_IN_A,
  OPTED_IN_B,
  PHAROS_URL,
  failure,
  groupLaunchOptions,
  pickUntil,
  seededMovie,
  signIn,
  startGroup,
  toggleUntil,
} from "../lib/together";

// 014 T026 - watch together in the pharos Dioxus UI, in two browsers.
//
// A starts a group from a title's "Watch together"; B opens the invite link
// `/ui/together/{group}` and joins. The group's play, pause and seek then
// reach both `<video>`s, held to `lib/sync-oracle.ts`'s tolerances.
//
// A and B sign in as the two seeded users who opted in to diagnostics, so
// every case also checks that neither browser reported an error-level client
// event (spec 016) while it ran.
//
// Needs the same server as the rest of this suite: `[server.native_api]`
// enabled, the seeded users and the seeded `fixture-1.webm` (see
// `just compat-dioxus-full`).

// Joining is a click, which is the gesture playback needs; the browser still
// wants autoplay allowed for the play the group schedules later. Muted.
test.use({ launchOptions: groupLaunchOptions });

test.describe("pharos Dioxus UI watch together", () => {
  // Each try's browsers, so afterEach leaves the group even when the test
  // fails. A group left behind would show in the next try's list (retries
  // run in the same server).
  let open: { context: BrowserContext; page: Page }[] = [];
  // The server's client-event counts when the case started.
  let start: ClientEventCounts = new Map();

  test.beforeEach(async ({ request }) => {
    // Settled, so the last case's closing pages are not counted in this one.
    start = await settledClientEvents(request, PHAROS_URL);
  });

  test.afterEach(async ({ request }) => {
    // Checked while the members are still in the group, and only for a case
    // that passed so far: a failure's own error says more.
    const passing = test.info().status === test.info().expectedStatus;
    const errors = passing
      ? errorEvents(delta(start, await clientEvents(request, PHAROS_URL)))
      : new Map();
    for (const { context, page } of open) {
      // The overlay hides when the pointer rests; moving wakes it.
      await page.mouse.move(20, 20).catch(() => {});
      await page
        .locator(".pharos-members")
        .getByRole("button", { name: "Leave" })
        .click({ timeout: 5_000 })
        .catch(() => {});
      await context.close();
    }
    open = [];
    expect(errors.size, `the members reported errors: ${line(errors)}`).toBe(0);
  });

  test("two browsers play, pause and seek in step", async ({ browser, request }) => {
    test.setTimeout(150_000);
    const { a, b, people, logs } = await startGroup(browser, request, open, "/fixture-1.webm", {
      accounts: [OPTED_IN_A, OPTED_IN_B],
    });
    try {
      const [byA] = people;

      // The group starts by itself once both members are ready.
      await waitUntilInSync(people);

      // A pauses; B pauses.
      await toggleUntil(byA, true);
      await assertPausedAll(people);

      // A plays again; the group resumes both together.
      await toggleUntil(byA, false);
      await waitUntilInSync(people);
      await toggleUntil(byA, true);
      await assertPausedAll(people);

      // A seeks with the bar; B converges on the same position.
      const bar = a.page.locator("#pharos-seek");
      const box = await bar.boundingBox();
      expect(box, "the seek bar is drawn").not.toBeNull();
      await bar.click({
        position: { x: (box?.width ?? 0) * 0.25, y: (box?.height ?? 2) / 2 },
      });
      await expect
        .poll(() => people[0].probe().then((p) => p.currentTime), { timeout: 15_000 })
        .toBeGreaterThan(5);
      const target = (await people[0].probe()).currentTime * 1000;
      await assertSeekConverged(people, target);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // B761/V711: starting a group from the player while the video plays must
  // not seek or stall it. It did: the group's play is struck at the place the
  // group was made, a moment behind the video, and the session seeked back to
  // it, so the video rebuffered (worst on the HLS engine, which flushes).
  for (const engine of ["direct", "rust"] as const) {
    test(`starting a group mid-playback leaves the video playing smoothly (${engine})`, async ({
      browser,
      request,
    }) => {
      test.setTimeout(120_000);
      const { nativeId } = await seededMovie(request, "/fixture-1.webm");
      const a = await signIn(browser, "A", OPTED_IN_A);
      open.push(a);
      const byA = new Member("A", a.page);
      try {
        if (engine !== "direct") {
          // The fixture plays directly; hide that so the page asks for HLS.
          await a.page.addInitScript(() => {
            const canPlayType = HTMLMediaElement.prototype.canPlayType;
            HTMLMediaElement.prototype.canPlayType = function (type: string) {
              return /mpegurl|webm|matroska/i.test(type) ? "" : canPlayType.call(this, type);
            };
          });
        }
        const query = engine === "direct" ? "" : `?engine=${engine}`;
        await a.page.goto(`${PHAROS_URL}/ui/watch/${nativeId}${query}`);
        await expect
          .poll(() => byA.probe().then((p) => (p.paused ? 0 : p.currentTime)), {
            message: "A's video plays",
            timeout: 30_000,
          })
          .toBeGreaterThan(3);
        // Every seek, stall or pause of the video from here on.
        await a.page.evaluate(() => {
          const w = window as unknown as { __hiccups: string[] };
          w.__hiccups = [];
          for (const ev of ["seeking", "waiting", "pause", "emptied"]) {
            document.addEventListener(
              ev,
              (e) => {
                const v = e.target as HTMLVideoElement;
                if (v instanceof HTMLVideoElement) {
                  w.__hiccups.push(`${ev}@${Math.round(v.currentTime * 1000)}`);
                }
              },
              true,
            );
          }
        });
        const before = (await byA.probe()).currentTime;

        await a.page.mouse.move(200, 200);
        await a.page.getByRole("button", { name: "Watch together" }).click();
        await expect(a.page.locator(".pharos-members")).toBeVisible({ timeout: 15_000 });
        // Past the readiness gate and the group's first play.
        await a.page.waitForTimeout(6_000);

        const hiccups = await a.page.evaluate(
          () => (window as unknown as { __hiccups: string[] }).__hiccups,
        );
        expect(hiccups, "the video neither seeked nor stalled").toEqual([]);
        const after = await byA.probe();
        expect(after.paused, "A's video plays on").toBe(false);
        expect(after.currentTime).toBeGreaterThan(before + 5);
      } catch (e) {
        throw new Error(`${e}\n${a.lines.join("\n")}`);
      }
    });
  }

  // V479: A is already watching when they start the group from the player.
  // The group starts where A's video is and A's video plays on; the invite
  // link the player shows brings B in at the group's place.
  test("a group started mid-watch keeps A's place and its invite link brings B in", async ({
    browser,
    request,
  }) => {
    test.setTimeout(150_000);
    const { nativeId } = await seededMovie(request, "/fixture-1.webm");
    const a = await signIn(browser, "A", OPTED_IN_A);
    open.push(a);
    const b = await signIn(browser, "B", OPTED_IN_B);
    open.push(b);
    const logs = () => [...a.lines, ...b.lines].join("\n");
    const byA = new Member("A", a.page);
    const byB = new Member("B", b.page);
    try {
      // A watches alone for a few seconds.
      await a.page.goto(`${PHAROS_URL}/ui/watch/${nativeId}`);
      await a.page.evaluate(() => {
        const v = document.getElementById("pharos-video") as HTMLVideoElement | null;
        if (v) v.muted = true;
      });
      await expect
        .poll(() => byA.probe().then((p) => (p.paused ? 0 : p.currentTime)), {
          message: "A's video plays",
          timeout: 30_000,
        })
        .toBeGreaterThan(3);
      const before = (await byA.probe()).currentTime;
      await expect(a.page.locator(".pharos-members")).toHaveCount(0);

      // A starts the group from the player's top bar.
      await a.page.mouse.move(200, 200);
      await a.page.getByRole("button", { name: "Watch together" }).click();
      await expect(a.page.locator(".pharos-members")).toBeVisible({ timeout: 15_000 });
      await expect(a.page).toHaveURL(new RegExp(`/ui/watch/${nativeId}$`));
      await expect(a.page.getByRole("button", { name: "Watch together" })).toHaveCount(0);

      // The invite panel opens with the group's link.
      const link = a.page.getByRole("textbox", { name: "Invite link" });
      await expect(link).toBeVisible({ timeout: 10_000 });
      const url = await link.inputValue();
      expect(url).toMatch(new RegExp(`^${PHAROS_URL}/ui/together/[A-Za-z0-9_-]+$`));
      await a.page.getByRole("button", { name: "Copy link", exact: true }).click();
      await expect(a.page.locator(".pharos-invite-note")).toHaveText(
        /^(Link copied|Press Ctrl\+C to copy the link)$/,
      );

      // A's video stayed where it was and plays on in the group.
      await expect
        .poll(() => byA.probe().then((p) => (p.paused ? 0 : p.currentTime)), {
          message: "A plays on from where they were",
          timeout: 15_000,
        })
        .toBeGreaterThan(before);
      await a.page.getByRole("button", { name: "Done" }).click();
      await expect(link).toHaveCount(0);

      // B follows the link and joins at the group's place.
      await b.page.goto(url);
      await b.page.getByRole("button", { name: "Join" }).click();
      await expect(b.page).toHaveURL(new RegExp(`/ui/watch/${nativeId}$`));
      for (const p of [a.page, b.page]) {
        await expect(p.locator(".pharos-member-list li")).toHaveCount(2, { timeout: 15_000 });
      }
      await waitUntilInSync([byA, byB]);
      // At the group's place, not the start: within the oracle's 1.5 s of
      // where A was. B's own resume point can sit just behind the group's
      // (an earlier run left it there), which the drift check closes by rate.
      expect((await byB.probe()).currentTime).toBeGreaterThan(before - 1.5);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // B590/V508: a member who opens a song while their group stays on a film
  // plays it on their own, with the queue's Mix button.
  test("a song opened while in a group on a film plays on its own, with Mix", async ({
    browser,
    browserName,
    request,
  }) => {
    // Playwright's Firefox has no audio output here: an `<audio>` element
    // fails with `OnMediaSinkAudioError` (MEDIA_ERR_DECODE) whatever the
    // prefs, while a video's audio track plays. The group logic under test
    // is the same in both browsers.
    test.skip(browserName === "firefox", "Playwright's Firefox cannot play an <audio> element here");
    test.setTimeout(120_000);
    const { nativeId } = await seededMovie(request, "/fixture-1.webm");
    const a = await signIn(browser, "A", OPTED_IN_A);
    open.push(a);
    const byA = new Member("A", a.page);
    try {
      await a.page.goto(`${PHAROS_URL}/ui/watch/${nativeId}`);
      await expect
        .poll(() => byA.probe().then((p) => (p.paused ? 0 : p.currentTime)), {
          message: "A's video plays",
          timeout: 30_000,
        })
        .toBeGreaterThan(1);
      await a.page.mouse.move(200, 200);
      await a.page.getByRole("button", { name: "Watch together" }).click();
      await expect(a.page.locator(".pharos-members")).toBeVisible({ timeout: 15_000 });
      await a.page.getByRole("button", { name: "Done" }).click();

      // A leaves the film in the app, still in the group, and finds a song.
      await a.page.mouse.move(220, 220);
      await a.page.getByRole("button", { name: "Back" }).click();
      await a.page.getByRole("combobox", { name: "Search all libraries" }).fill("carefree");
      const hit = a.page
        .getByRole("option")
        .filter({ hasText: /carefree/i })
        .first()
        .getByRole("link");
      await expect(hit).toBeVisible({ timeout: 15_000 });
      await hit.click();
      await a.page.getByRole("link", { name: /^(Play|Resume)$/ }).click();
      // The film was shrunk, so the song may start in the small player.
      await expect(a.page.locator(".pharos-listen")).toHaveCount(1, { timeout: 15_000 });
      const expand = a.page.locator(".pharos-stage").getByRole("button", { name: "Expand" });
      if (await expand.isVisible()) {
        await expand.click();
      }
      await expect(a.page.locator(".pharos-listen")).toBeVisible({ timeout: 15_000 });

      await a.page.locator(".pharos-queue-toggle").click();
      const panel = a.page.getByRole("complementary", { name: "Queue" });
      await expect(panel).toBeVisible();
      await expect(panel.getByRole("button", { name: "Mix", exact: true })).toBeVisible();
    } catch (e) {
      throw await failure(e, a, a, () => a.lines.join("\n"));
    }
  });

  // 014 US7 and US8 (T042). 07-test-subtitles.webm carries one audio track and
  // one English WebVTT subtitle; fixture-1.webm has neither a second audio nor
  // any subtitle, so the group's pick would have nothing to land on there.
  test("the group's activity and subtitle pick reach B, unless B is on their own tracks", async ({
    browser,
    request,
  }) => {
    test.setTimeout(150_000);
    const { a, b, people, logs } = await startGroup(
      browser,
      request,
      open,
      "/07-test-subtitles.webm",
      { subtitled: true, accounts: [OPTED_IN_A, OPTED_IN_B] },
    );
    try {
      const [byA] = people;
      await waitUntilInSync(people);

      // A pauses; B's page says so, naming the member.
      await toggleUntil(byA, true);
      await expect(b.page.locator(".pharos-activity-line").last()).toHaveText(
        new RegExp(`^${OPTED_IN_A.name} paused at \\d+:\\d\\d$`),
        { timeout: 10_000 },
      );

      // A picks the subtitle; the group moves B's picker with it.
      const subtitles = (p: Page) => p.getByRole("combobox", { name: "Subtitles", exact: true });
      const track = await subtitles(a.page).locator("option").nth(1).getAttribute("value");
      expect(track, "a subtitle track is offered").toMatch(/^\d+$/);
      await expect(subtitles(b.page)).toHaveValue("off");
      // The server starts a user on the subtitle they last picked for the
      // item, and this case ends with A's on: an earlier run leaves A showing
      // it, and picking what is shown sends nothing. Start A from off.
      if ((await subtitles(a.page).inputValue()) !== "off") {
        await pickUntil(a.page, "Subtitles", "off", () =>
          expect(subtitles(a.page)).toHaveValue("off", { timeout: 5_000 }),
        );
      }
      await pickUntil(a.page, "Subtitles", track!, () =>
        expect(subtitles(b.page)).toHaveValue(track!, { timeout: 5_000 }),
      );
      await expect(subtitles(a.page)).toHaveValue(track!);
      await expect(b.page.locator(".pharos-activity-line").last()).toContainText(
        "turned subtitles to",
      );

      // B takes "Just me"; A's strip marks B.
      await pickUntil(b.page, "Tracks", "me", () =>
        expect(a.page.locator(".pharos-activity-line").last()).toHaveText(
          /is on their own tracks$/,
          { timeout: 5_000 },
        ),
      );
      await expect(b.page.getByRole("combobox", { name: "Tracks", exact: true })).toHaveValue("me");

      // A turns subtitles off. B hears it (its page says so) and keeps its own.
      await pickUntil(a.page, "Subtitles", "off", () =>
        expect(b.page.locator(".pharos-activity-line").last()).toHaveText(
          /turned subtitles off$/,
          { timeout: 5_000 },
        ),
      );
      await expect(subtitles(a.page)).toHaveValue("off");
      await expect(subtitles(b.page)).toHaveValue(track!);

      // Back on "Follow group": B takes the group's pick (off) again.
      await pickUntil(b.page, "Tracks", "follow", () =>
        expect(subtitles(b.page)).toHaveValue("off", { timeout: 5_000 }),
      );
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // Any member can seek, either way, playing or paused, and the group goes
  // with them. A seek while playing holds the group until every member has
  // the new position loaded, then starts them together: each member reports
  // that wait (`groupWait`).
  test("seeking forward and back, by either member, moves both", async ({ browser, request }) => {
    test.setTimeout(180_000);
    const { a, b, people, logs } = await startGroup(browser, request, open, "/fixture-1.webm", {
      accounts: [OPTED_IN_A, OPTED_IN_B],
    });
    const [byA, byB] = people;
    try {
      await waitUntilInSync(people);

      // A jumps forward to 60% (72 s of 120 s) while the group plays.
      let before = await clientEvents(request, PHAROS_URL);
      await seekTo(byA, 0.6);
      await bothPast(people, 65);
      await waitUntilInSync(people);
      await waitsReported(request, before, "after A's seek forward");
      // B's page names who moved the group, and where to (the newest line
      // may already be the restart that followed).
      await expect(
        b.page
          .locator(".pharos-activity-line")
          .filter({ hasText: new RegExp(`^${OPTED_IN_A.name} skipped to 1:1\\d$`) }),
      ).not.toHaveCount(0);

      // B jumps back to 10% (12 s).
      before = await clientEvents(request, PHAROS_URL);
      await seekTo(byB, 0.1);
      await expect
        .poll(() => byA.probe().then((p) => p.currentTime), {
          message: "B's seek back reaches A",
          timeout: 15_000,
        })
        .toBeLessThan(30);
      await waitUntilInSync(people);
      await waitsReported(request, before, "after B's seek back");

      // Paused, B seeks forward to 40% (48 s): both stay paused, there.
      await toggleUntil(byA, true);
      await assertPausedAll(people);
      await seekTo(byB, 0.4);
      await expect
        .poll(() => byA.probe().then((p) => p.currentTime), {
          message: "B's paused seek reaches A",
          timeout: 15_000,
        })
        .toBeGreaterThan(40);
      await assertSeekConverged(people, (await byB.probe()).currentTime * 1000);
      await assertPausedAll(people);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // 014 US7: the group's audio pick, like its subtitle pick, reaches a
  // following member, whose player loads the new track and plays on in step.
  test("the group's audio pick reaches B and both play on in step", async ({
    browser,
    request,
  }) => {
    test.setTimeout(180_000);
    const { a, b, people, logs } = await startGroup(
      browser,
      request,
      open,
      "/multitrack.mkv",
      { accounts: [OPTED_IN_A, OPTED_IN_B] },
    );
    const audio = (p: Page) => p.getByRole("combobox", { name: "Audio", exact: true });
    try {
      await waitUntilInSync(people);
      // Mid-film, as a viewer would.
      await bothPast(people, 5);
      const first = await audio(a.page).inputValue();
      const second = await audio(a.page).locator("option").nth(1).getAttribute("value");
      expect(second, "a second audio track is offered").toMatch(/^\d+$/);
      expect(second).not.toBe(first);
      await expect(audio(b.page)).toHaveValue(first);

      // A switches to the second track; B's picker and player follow.
      await pickUntil(a.page, "Audio", second!, () =>
        expect(audio(b.page)).toHaveValue(second!, { timeout: 5_000 }),
      );
      await expect(audio(a.page)).toHaveValue(second!);
      await expect(b.page.locator(".pharos-activity-line").last()).toContainText(
        `${OPTED_IN_A.name} switched audio`,
      );
      await waitUntilInSync(people);

      // B switches back; A follows.
      await pickUntil(b.page, "Audio", first, () =>
        expect(audio(a.page)).toHaveValue(first, { timeout: 5_000 }),
      );
      await waitUntilInSync(people);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // 014 US9: the episode skips move the whole group, not just the member who
  // pressed them, and an episode's end, where both members' players advance
  // on their own, moves the group once.
  test("next and previous episode, and an episode's end, move the whole group", async ({
    browser,
    request,
  }) => {
    test.setTimeout(240_000);
    const episode = (n: number) => `/Playwright Show - S01E0${n}.webm`;
    const { a, b, people, logs } = await startGroup(browser, request, open, episode(1), {
      accounts: [OPTED_IN_A, OPTED_IN_B],
    });
    const [byA, byB] = people;
    const [e1, e2, e3] = await Promise.all(
      [1, 2, 3].map(async (n) => (await seededMovie(request, episode(n))).nativeId),
    );
    const onEpisode = async (id: string, why: string) => {
      for (const p of [a.page, b.page]) {
        await expect(p, why).toHaveURL(new RegExp(`/ui/watch/${id}$`), { timeout: 15_000 });
        await expect(p.locator(".pharos-member-list li"), why).toHaveCount(2, {
          timeout: 15_000,
        });
      }
      await waitUntilInSync(people);
    };
    const skip = async (m: typeof byA, name: "Next episode" | "Previous episode") => {
      // The controls hide while the pointer rests; moving wakes them.
      await m.page.mouse.move(200, 200);
      await m.page.getByRole("button", { name, exact: true }).click();
    };
    try {
      await waitUntilInSync(people);

      // A skips forward: both land on episode 2 and play it together.
      let moves = await moveCounts(request);
      await skip(byA, "Next episode");
      await onEpisode(e2, "A's next episode brings both to episode 2");
      expect(await movesSince(request, moves), "one group move").toEqual({ moved: 1, stale: 0 });

      // B skips back: both return to episode 1.
      moves = await moveCounts(request);
      await skip(byB, "Previous episode");
      await onEpisode(e1, "B's previous episode brings both back to episode 1");
      expect(await movesSince(request, moves), "one group move").toEqual({ moved: 1, stale: 0 });

      // Into episode 2, then to its last seconds: each member's player
      // advances at the end, and the group moves to episode 3 once (the
      // second advance names the entry the first replaced, so is stale).
      await skip(byA, "Next episode");
      await onEpisode(e2, "A's next episode brings both to episode 2 again");
      moves = await moveCounts(request);
      await seekTo(byA, 0.97);
      await onEpisode(e3, "episode 2's end brings both to episode 3");
      const ended = await movesSince(request, moves);
      expect(ended.moved, `the end moves the group once: ${JSON.stringify(ended)}`).toBe(1);
      // Still in step, and still one group: a pause from B reaches A.
      await toggleUntil(byB, true);
      await assertPausedAll(people);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // B894: a deploy closes every member's connection. Each tab reconnects and
  // joins its group again over the new one; before that fix both tabs stayed
  // shown in the group with a dead membership, so the next episode reached
  // only the member who chose it and nothing synced after (2026-11-08).
  test("after both connections drop, an episode change and its end still move the whole group", async ({
    browser,
    request,
  }) => {
    test.setTimeout(240_000);
    const episode = (n: number) => `/Playwright Show - S01E0${n}.webm`;
    const { a, b, people, logs } = await startGroup(browser, request, open, episode(1), {
      accounts: [OPTED_IN_A, OPTED_IN_B],
      trackSockets: true,
    });
    const [byA, byB] = people;
    const [e2, e3] = await Promise.all(
      [2, 3].map(async (n) => (await seededMovie(request, episode(n))).nativeId),
    );
    const onEpisode = async (id: string, why: string) => {
      for (const p of [a.page, b.page]) {
        await expect(p, why).toHaveURL(new RegExp(`/ui/watch/${id}$`), { timeout: 15_000 });
        await expect(p.locator(".pharos-member-list li"), why).toHaveCount(2, {
          timeout: 15_000,
        });
      }
      await waitUntilInSync(people);
    };
    try {
      await waitUntilInSync(people);

      await Promise.all([dropConnections(a.page), dropConnections(b.page)]);
      for (const [label, lines] of [
        ["A", a.lines],
        ["B", b.lines],
      ] as const) {
        await expect
          .poll(() => lines.join("\n"), {
            message: `${label} joins its group again over the new connection`,
            timeout: 30_000,
          })
          .toMatch(/pharos: group rejoined reason=reconnect/);
      }
      await waitUntilInSync(people);

      // A skips forward: both land on episode 2 and play it together.
      let moves = await moveCounts(request);
      await byA.page.mouse.move(200, 200);
      await byA.page.getByRole("button", { name: "Next episode", exact: true }).click();
      await onEpisode(e2, "A's next episode after the drop brings both to episode 2");
      expect(await movesSince(request, moves), "one group move").toEqual({ moved: 1, stale: 0 });

      // B's pause and seek still reach A.
      await toggleUntil(byB, true);
      await assertPausedAll(people);
      await seekTo(byB, 0.4);
      await assertSeekConverged(people, (await byB.probe()).currentTime * 1000);
      await assertPausedAll(people);

      // Played to its end, episode 2 moves both on to episode 3 once.
      await toggleUntil(byB, false);
      await waitUntilInSync(people);
      moves = await moveCounts(request);
      await seekTo(byA, 0.97);
      await onEpisode(e3, "episode 2's end brings both to episode 3");
      const ended = await movesSince(request, moves);
      expect(ended.moved, `the end moves the group once: ${JSON.stringify(ended)}`).toBe(1);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // 014 US10: in a group, a title page's "Play for the group" moves the
  // group to that title, rather than leaving it for a new group of one.
  test("another film's Play for the group moves the whole group to it", async ({
    browser,
    request,
  }) => {
    test.setTimeout(180_000);
    const { a, b, people, logs } = await startGroup(browser, request, open, "/fixture-1.webm", {
      accounts: [OPTED_IN_A, OPTED_IN_B],
    });
    const { movie: other, nativeId: otherId } = await seededMovie(request, "/fixture-2.webm");
    try {
      await waitUntilInSync(people);

      // A leaves the film in the app, still in the group, and opens another.
      await a.page.mouse.move(220, 220);
      await a.page.getByRole("button", { name: "Back" }).click();
      await a.page.getByRole("combobox", { name: "Search all libraries" }).fill(other.Name);
      const hit = a.page
        .getByRole("option")
        .filter({ hasText: other.Name })
        .first()
        .getByRole("link");
      await expect(hit).toBeVisible({ timeout: 15_000 });
      await hit.click();
      await expect(a.page).toHaveURL(new RegExp(`/ui/title/${otherId}$`));
      // In a group the title offers to move it, not to start another.
      await expect(a.page.getByRole("button", { name: /^Watch together/ })).toHaveCount(0);
      const moves = await moveCounts(request);
      await a.page.getByRole("button", { name: /^(Play|Resume) for the group$/ }).click();

      // B, on the group's player, is taken to the new film. A's film was
      // shrunk to the floating player, which plays it in place, as any play
      // does there (spec 020 FR-001).
      await expect(b.page).toHaveURL(new RegExp(`/ui/watch/${otherId}$`), { timeout: 15_000 });
      for (const p of [a.page, b.page]) {
        await expect
          .poll(
            () =>
              p.evaluate(
                () => (document.getElementById("pharos-video") as HTMLVideoElement | null)?.currentSrc ?? "",
              ),
            { message: "each member's player plays the new film", timeout: 15_000 },
          )
          .toContain(`/videos/${other.Id}/`);
      }
      await expect(b.page.locator(".pharos-member-list li")).toHaveCount(2, { timeout: 15_000 });
      await waitUntilInSync(people);
      expect(await movesSince(request, moves), "one group move").toEqual({ moved: 1, stale: 0 });
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // B664: a member who joins a paused group waits at the group's position,
  // not at their own resume point (B has one 70 s in, from watching alone).
  test("a member who joins a paused group waits at its position, not their own", async ({
    browser,
    request,
  }) => {
    test.setTimeout(180_000);
    const { nativeId } = await seededMovie(request, "/fixture-1.webm");
    const solo = await signIn(browser, "B alone", OPTED_IN_B);
    open.push(solo);
    const alone = new Member("B alone", solo.page);
    await solo.page.goto(`${PHAROS_URL}/ui/watch/${nativeId}`);
    await expect
      .poll(() => alone.probe().then((p) => p.currentTime), { timeout: 30_000 })
      .toBeGreaterThan(1);
    await seekTo(alone, 0.6);
    await expect
      .poll(() => alone.probe().then((p) => p.currentTime), { timeout: 15_000 })
      .toBeGreaterThan(70);
    // Closing the player saves where B is.
    await solo.page.mouse.move(220, 220);
    await solo.page.getByRole("button", { name: "Back" }).click();
    await solo.context.close();
    open.splice(open.indexOf(solo), 1);

    const { a, b, people, logs } = await startGroup(browser, request, open, "/fixture-1.webm", {
      accounts: [OPTED_IN_A, OPTED_IN_B],
      pausedBeforeJoin: true,
    });
    try {
      await assertPausedAll(people);
      // B is put at the group's position as it finishes loading; a paused
      // group corrects nothing after that, so where B settles is final.
      await expect
        .poll(
          async () => {
            const [pa, pb] = await Promise.all(people.map((m) => m.probe()));
            return Math.abs(pa.currentTime - pb.currentTime);
          },
          {
            message: "B waits at the group's position, not at its own resume point",
            timeout: 10_000,
          },
        )
        .toBeLessThan(1);
      await assertPausedAll(people);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });

  // B665: a member whose tab reloads is back in the group, on its film and in
  // step, and the others still see two members, not a third or a ghost.
  test("a member who reloads the page is back in the group, in step", async ({
    browser,
    request,
  }) => {
    test.setTimeout(180_000);
    const { a, b, people, logs } = await startGroup(browser, request, open, "/fixture-1.webm", {
      accounts: [OPTED_IN_A, OPTED_IN_B],
    });
    try {
      await waitUntilInSync(people);
      await b.page.reload();
      await expect(b.page.locator(".pharos-member-list li")).toHaveCount(2, { timeout: 20_000 });
      await waitUntilInSync(people);
      await expect(a.page.locator(".pharos-member-list li")).toHaveCount(2);
      // Still one group: a pause from the reloaded tab reaches A.
      await toggleUntil(people[1], true);
      await assertPausedAll(people);
    } catch (e) {
      throw await failure(e, a, b, logs);
    }
  });
});

/** Clicks `member`'s seek bar at `fraction` of its width. */
async function seekTo(member: Member, fraction: number) {
  // The controls hide while the pointer rests; moving wakes them.
  await member.page.mouse.move(200, 200);
  const bar = member.page.locator("#pharos-seek");
  const box = await bar.boundingBox();
  expect(box, `${member.label}'s seek bar is drawn`).not.toBeNull();
  await bar.click({
    position: { x: (box?.width ?? 0) * fraction, y: (box?.height ?? 2) / 2 },
  });
}

/** Waits for every member's video to pass `seconds`. */
async function bothPast(people: Member[], seconds: number) {
  for (const m of people) {
    await expect
      .poll(() => m.probe().then((p) => p.currentTime), {
        message: `${m.label} reaches ${seconds} s`,
        timeout: 15_000,
      })
      .toBeGreaterThan(seconds);
  }
}

/** Both members report their wait for the group to start again (`groupWait`). */
async function waitsReported(
  request: APIRequestContext,
  before: ClientEventCounts,
  when: string,
) {
  let seen: ClientEventCounts = new Map();
  try {
    await expect
      .poll(
        async () => {
          seen = delta(before, await clientEvents(request, PHAROS_URL));
          return seen.get("groupWait/info") ?? 0;
        },
        { message: `each member reports its wait ${when}`, timeout: 15_000 },
      )
      .toBeGreaterThanOrEqual(2);
  } catch (e) {
    throw new Error(`${(e as Error).message}\ncounted since the seek: ${line(seen)}`);
  }
}

/** The server's `pharos_syncplay_move_to_item_total` counts by outcome. */
async function moveCounts(request: APIRequestContext): Promise<Map<string, number>> {
  const text = await (await request.get(`${PHAROS_URL}/metrics`)).text();
  const out = new Map<string, number>();
  for (const m of text.matchAll(
    /^pharos_syncplay_move_to_item_total\{[^}]*outcome="(\w+)"[^}]*\}\s+(\S+)/gm,
  )) {
    out.set(m[1], (out.get(m[1]) ?? 0) + Number(m[2]));
  }
  return out;
}

/** The moved and stale group moves since `before`. */
async function movesSince(request: APIRequestContext, before: Map<string, number>) {
  const now = await moveCounts(request);
  const d = (k: string) => (now.get(k) ?? 0) - (before.get(k) ?? 0);
  return { moved: d("moved"), stale: d("stale") };
}
