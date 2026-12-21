import { test, expect, type APIRequestContext, type Page } from "@playwright/test";

// Spec 051 FR-601 / FR-602 (T051-600 stand-in): the TV's WebView has no
// `:has()`. An engine that does not know a pseudo-class drops the whole rule
// it sits in, so every state the stylesheet read through `:has()` (the full
// player hiding the page under it, room kept for the mini bar, the reader
// locking the page's scroll, the letter and year rails' gutter) was lost on
// the TV. Here the page runs at the TV's viewport and user agent with every
// `:has()` rule deleted from the stylesheet, as that WebView would, and each
// state must still hold: the app now sets those states as classes and data
// attributes, so no layout rule needs `:has()`.

const PHAROS_URL = process.env.PHAROS_URL ?? "http://127.0.0.1:8096";
const TEST_USER = process.env.PHAROS_TEST_USER ?? "playwright";
const TEST_PASS = process.env.PHAROS_TEST_PASS ?? "playwright-test-pw";

// The TCL Google TV's WebView, whose CSS viewport is 960 x 540.
test.use({
  viewport: { width: 960, height: 540 },
  userAgent:
    "Mozilla/5.0 (Linux; Android 12; Smart TV Pro Build/STT2.221228.001; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/156.0.8078.47 Mobile Safari/537.36 GoogleTV",
});

/**
 * Delete every rule whose selector uses `:has(`, inside `@media` and
 * `@supports` too, as a WebView without `:has()` drops it at parse time.
 * Returns how many went, so a run that deleted nothing is seen.
 */
const dropHas = (page: Page) =>
  page.evaluate(() => {
    let dropped = 0;
    const walk = (list: CSSRuleList, remove: (i: number) => void) => {
      for (let i = list.length - 1; i >= 0; i--) {
        const rule = list[i];
        if (rule instanceof CSSStyleRule && rule.selectorText.includes(":has(")) {
          remove(i);
          dropped++;
        } else if (rule instanceof CSSGroupingRule) {
          walk(rule.cssRules, (j) => rule.deleteRule(j));
        }
      }
    };
    for (const sheet of Array.from(document.styleSheets)) {
      try {
        walk(sheet.cssRules, (i) => sheet.deleteRule(i));
      } catch {
        // A cross-origin sheet cannot be read; pharos.css is same-origin.
      }
    }
    return dropped;
  });

async function signIn(page: Page, request: APIRequestContext): Promise<string> {
  const probe = await request.get(`${PHAROS_URL}/pharos/session`, {
    headers: { Accept: "application/json" },
  });
  test.skip(
    probe.status() !== 405,
    `native API is not enabled (status ${probe.status()}); skipping native test`,
  );
  const auth = await request.post(`${PHAROS_URL}/Users/AuthenticateByName`, {
    headers: {
      "Content-Type": "application/json",
      "X-Emby-Authorization": `MediaBrowser Client="playwright", Device="pw", DeviceId="pw-tv-no-has-${Date.now()}", Version="0"`,
    },
    data: { Username: TEST_USER, Pw: TEST_PASS },
  });
  expect(auth.ok(), `the seeded test user ${TEST_USER} signs in`).toBe(true);
  const { AccessToken: token, User: user } = await auth.json();
  const json = async (path: string) =>
    (await request.get(`${PHAROS_URL}${path}`, { headers: { "X-Emby-Token": token } })).json();
  await page.goto("/ui/");
  await page.locator("#signin-name").fill(TEST_USER);
  await page.locator("#signin-password").fill(TEST_PASS);
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.locator(".pharos-shell-bar")).toBeVisible({ timeout: 15_000 });
  await expect(page.locator("html")).toHaveAttribute("data-device", "tv");
  // A Bulk film, its native id (the seed's browse-paging library).
  const views = await json(`/Users/${user.Id}/Views`);
  const bulk = views.Items?.find((i: { Name: string }) => i.Name === "Bulk");
  expect(bulk, "the seed has a Bulk library").toBeTruthy();
  let film: { Id: string } | undefined;
  await expect
    .poll(
      async () => {
        film = (
          await json(`/Users/${user.Id}/Items?ParentId=${bulk.Id}&Recursive=true&IncludeItemTypes=Movie&Limit=1`)
        ).Items?.[0];
        return !!film;
      },
      { timeout: 60_000 },
    )
    .toBe(true);
  return BigInt(`0x${film!.Id}`).toString();
}

const style = (page: Page, selector: string, prop: string) =>
  page.evaluate(
    ([s, p]) => {
      const el = document.querySelector(s);
      return el ? getComputedStyle(el).getPropertyValue(p) : "(missing)";
    },
    [selector, prop] as const,
  );

test.describe("TV WebView without :has() (spec 051 FR-601)", () => {
  test("the full player hides the page under it and the mini bar keeps room for itself", async ({
    page,
    request,
  }) => {
    const film = await signIn(page, request);
    expect(await dropHas(page), "pharos.css had its :has() rules dropped").toBeGreaterThan(0);

    await page.goto(`/ui/watch/${film}`);
    await expect(page.locator(".pharos-stage.is-full .pharos-controls")).toBeAttached({ timeout: 30_000 });
    await dropHas(page);
    // The page under the full player neither scrolls nor takes the focus.
    await expect.poll(() => style(page, "body", "overflow-y")).toBe("hidden");
    await expect.poll(() => style(page, ".pharos-shell", "visibility")).toBe("hidden");

    // Shrink to the bar along the bottom: the page keeps room for it.
    // In-app, not goBack(): the player was opened by a page load, so going
    // back would load the earlier page afresh, without the player.
    // The banner is hidden under the full player, so no role lookup.
    await page.locator('.pharos-shell a[href="/ui/"]').first().evaluate((a: HTMLElement) => a.click());
    await expect(page.locator(".pharos-stage:not(.is-full)")).toBeAttached({ timeout: 15_000 });
    const mini = page.getByRole("button", { name: "Mini bar" });
    if (await mini.isVisible()) await mini.click();
    await expect(page.locator(".pharos-stage.is-mini")).toBeAttached();
    await dropHas(page);
    await expect.poll(() => style(page, "body", "overflow-y")).not.toBe("hidden");
    await expect.poll(() => style(page, ".pharos-shell", "visibility")).toBe("visible");
    const pad = parseFloat(await style(page, ".pharos-main", "padding-bottom"));
    // The gutter plus the 4rem bar: more than the bar alone.
    expect(pad, "the page keeps room for the mini bar").toBeGreaterThan(64);
    await expect
      .poll(() => style(page, "html", "scroll-padding-bottom").then(parseFloat))
      .toBeGreaterThan(64);
  });

  test("a library with the letter rail keeps a gutter for it", async ({ page, request }) => {
    await signIn(page, request);
    await page.locator("section.pharos-rail h2 a", { hasText: /^Bulk$/ }).click();
    await expect(page.locator(".pharos-browse .pharos-letters")).toBeAttached({ timeout: 15_000 });
    await dropHas(page);
    const pad = parseFloat(await style(page, ".pharos-browse", "padding-right"));
    expect(pad, "room kept for the A to Z rail").toBeGreaterThanOrEqual(36);
  });
});
