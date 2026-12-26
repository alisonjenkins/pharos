import { test, expect, type APIRequestContext, type Page } from "@playwright/test";

// Spec 051 FR-401/402: a home tile's menu, by right click or the Menu key,
// takes a title off Continue watching, and the flash line's Undo puts it
// back. The host tests call the handlers direct; this drives the real
// buttons, where a handler that panics in the browser (a held signal
// borrow, a task scoped to a line that has gone) shows as nothing
// happening. Each case uses a fresh account, so its resume rows are its own.

const PHAROS_URL = process.env.PHAROS_URL ?? "http://127.0.0.1:8096";
const TEST_USER = process.env.PHAROS_TEST_USER ?? "playwright";
const TEST_PASS = process.env.PHAROS_TEST_PASS ?? "playwright-test-pw";
const PASSWORD = "tile-menu-pass";
// The seed's first clip, two minutes long.
const CLIP = "00000000000000000000000000000001";

function authHeader(device: string, token?: string): string {
  const base = `MediaBrowser Client="playwright", Device="pw", DeviceId="${device}", Version="0"`;
  return token ? `${base}, Token="${token}"` : base;
}

/**
 * Signs `name` in over the Jellyfin API. A missing seeded administrator
 * skips the case (no test user on this server); an account the case just
 * made must sign in, so its failure fails the case.
 */
async function signInApi(
  request: APIRequestContext,
  name: string,
  password: string,
  seeded = false,
): Promise<{ token: string; userId: string }> {
  const auth = await request.post(`${PHAROS_URL}/Users/AuthenticateByName`, {
    headers: {
      "Content-Type": "application/json",
      "X-Emby-Authorization": authHeader(`pw-tilemenu-${name}`),
    },
    data: { Username: name, Pw: password },
  });
  if (seeded) {
    test.skip(!auth.ok(), `pharos has no seeded test user (${name})`);
  } else {
    expect(auth.ok(), `the new viewer ${name} could not sign in: ${auth.status()}`).toBeTruthy();
  }
  const { AccessToken: token, User: user } = await auth.json();
  return { token, userId: user.Id };
}

/** A fresh account with the seed's first clip half a minute in. */
async function viewerPartWay(request: APIRequestContext, tag: string): Promise<string> {
  const probe = await request.get(`${PHAROS_URL}/pharos/session`, {
    headers: { Accept: "application/json" },
  });
  test.skip(
    probe.status() !== 405,
    `native API is not enabled (status ${probe.status()}); skipping native test`,
  );
  const admin = await signInApi(request, TEST_USER, TEST_PASS, true);
  const name = `pw-tilemenu-${tag}-${Date.now()}`;
  const created = await request.post(`${PHAROS_URL}/Users/New`, {
    headers: { "X-Emby-Token": admin.token, "Content-Type": "application/json" },
    data: { Name: name, Password: PASSWORD },
  });
  expect(created.ok()).toBeTruthy();
  const viewer = await signInApi(request, name, PASSWORD);
  const stopped = await request.post(`${PHAROS_URL}/Sessions/Playing/Stopped`, {
    headers: {
      "X-Emby-Authorization": authHeader(`pw-tilemenu-${name}`, viewer.token),
      "Content-Type": "application/json",
    },
    data: { ItemId: CLIP, PositionTicks: 30 * 10_000_000 },
  });
  expect(stopped.ok()).toBeTruthy();
  return name;
}

async function signIn(page: Page, name: string): Promise<void> {
  await page.goto("/ui/");
  await page.locator("#signin-name").fill(name);
  await page.locator("#signin-password").fill(PASSWORD);
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.locator(".pharos-shell-bar")).toBeVisible({ timeout: 15_000 });
}

const continueWatching = (page: Page) =>
  page.locator("section.pharos-rail", {
    has: page.getByRole("heading", { name: "Continue watching" }),
  });

test("Remove from Continue watching, then Undo, puts the title back", async ({
  page,
  request,
}) => {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await signIn(page, await viewerPartWay(request, "undo"));

  const rail = continueWatching(page);
  await expect(rail).toBeVisible({ timeout: 15_000 });
  await rail.locator("li a").first().click({ button: "right" });
  const menu = page.getByRole("dialog", { name: /^Options for / });
  await expect(menu).toBeVisible();
  await menu.getByRole("button", { name: "Remove from Continue watching" }).click();

  await expect(rail).toHaveCount(0);
  const undo = page.locator(".pharos-flash-undo");
  await expect(undo).toBeVisible();
  await undo.click();

  await expect(continueWatching(page)).toBeVisible({ timeout: 10_000 });
  expect(errors).toEqual([]);
});

test("the Menu key opens a tile's menu and Escape hands focus back", async ({
  page,
  request,
}) => {
  await signIn(page, await viewerPartWay(request, "key"));
  const tile = continueWatching(page).locator("li a").first();
  await expect(tile).toBeVisible({ timeout: 15_000 });
  await tile.focus();
  await page.keyboard.press("ContextMenu");

  const menu = page.getByRole("dialog", { name: /^Options for / });
  await expect(menu).toBeVisible();
  const first = menu.getByRole("button", { name: "Remove from Continue watching" });
  await expect(first).toBeFocused();
  // Home stays in the menu rather than reaching the page behind it.
  await page.keyboard.press("End");
  await page.keyboard.press("Home");
  await expect(first).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(tile).toBeFocused();
  // Tab closes the menu too, handing focus back to the tile: it never
  // leaves an open menu that Escape cannot reach.
  await page.keyboard.press("ContextMenu");
  await expect(first).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(menu).toHaveCount(0);
  await expect(tile).toBeFocused();
});
