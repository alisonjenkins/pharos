import { test, expect, BrowserContext, Page } from "@playwright/test";
import { PHAROS_URL, groupLaunchOptions, seededMovie, signIn } from "../lib/together";

// 051 T051-604 (FR-604): where the browser has a share sheet the invite
// offers Share in place of Copy link, and the link goes to the sheet.
//
// Headless Chromium on Linux has no `navigator.share`, so each case stubs one
// before the page loads; the stub records what it was given and answers as
// the case asks (`__shareAnswer`): resolve, or reject with a named error.
// The clipboard is stubbed the same way (`__copies`, `__copyAnswer`), so a
// refused share's fallback is checked to receive the invite link.
//
// Needs the server `just compat-dioxus-full` starts (native API, seeded users,
// `fixture-1.webm`).

test.use({ launchOptions: groupLaunchOptions });

type Shared = { url?: string; text?: string; title?: string };

declare global {
  interface Window {
    __shares: Shared[];
    __shareAnswer: string;
    __copies: string[];
    __copyAnswer: string;
  }
}

async function stubSheetAndClipboard(context: BrowserContext) {
  await context.addInitScript(() => {
    window.__shares = [];
    window.__shareAnswer = "resolve";
    Object.defineProperty(navigator, "share", {
      configurable: true,
      value: (data: Shared) => {
        window.__shares.push(data);
        const answer = window.__shareAnswer;
        if (answer === "resolve") return Promise.resolve();
        return Promise.reject(new DOMException("stubbed", answer));
      },
    });
    window.__copies = [];
    window.__copyAnswer = "resolve";
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: (text: string) => {
          window.__copies.push(text);
          const answer = window.__copyAnswer;
          if (answer === "resolve") return Promise.resolve();
          return Promise.reject(new DOMException("stubbed", answer));
        },
      },
    });
  });
}

test.describe("pharos Dioxus UI invite share", () => {
  let open: { context: BrowserContext; page: Page }[] = [];

  test.afterEach(async () => {
    for (const { context, page } of open) {
      await page.mouse.move(20, 20).catch(() => {});
      await page
        .locator(".pharos-members")
        .getByRole("button", { name: "Leave" })
        .click({ timeout: 5_000 })
        .catch(() => {});
      await context.close();
    }
    open = [];
  });

  for (const { answer, copy, outcome, note, copied } of [
    {
      answer: "resolve",
      copy: "resolve",
      outcome: "share=shared reason=none fallback=none",
      note: null,
      copied: false,
    },
    {
      answer: "AbortError",
      copy: "resolve",
      outcome: "share=cancelled reason=none fallback=none",
      note: null,
      copied: false,
    },
    {
      answer: "NotAllowedError",
      copy: "resolve",
      outcome: "share=failed reason=rejected:NotAllowedError fallback=copied",
      note: "Link copied",
      copied: true,
    },
    {
      answer: "NotAllowedError",
      copy: "NotAllowedError",
      outcome: "share=failed reason=rejected:NotAllowedError fallback=copy_refused",
      note: "Could not share the link",
      copied: true,
    },
  ]) {
    test(`Share hands the invite to the sheet (share ${answer}, copy ${copy})`, async ({
      browser,
      request,
    }) => {
      test.setTimeout(90_000);
      const { nativeId } = await seededMovie(request, "/fixture-1.webm");
      const a = await signIn(browser, "A");
      open.push(a);
      await stubSheetAndClipboard(a.context);
      try {
        await a.page.goto(`${PHAROS_URL}/ui/watch/${nativeId}`);
        await a.page.evaluate(
          ([s, c]) => {
            window.__shareAnswer = s;
            window.__copyAnswer = c;
          },
          [answer, copy],
        );
        await a.page.mouse.move(200, 200);
        await a.page.getByRole("button", { name: "Watch together" }).click();
        const link = a.page.getByRole("textbox", { name: "Invite link" });
        await expect(link).toBeVisible({ timeout: 15_000 });
        const url = await link.inputValue();

        await expect(a.page.getByRole("button", { name: "Copy link", exact: true })).toHaveCount(0);
        await a.page.getByRole("button", { name: "Share" }).click();

        await expect
          .poll(() => a.page.evaluate(() => window.__shares), { timeout: 5_000 })
          .toEqual([{ url }]);
        await expect
          .poll(() => a.lines.find((l) => l.includes("pharos: invite send ")) ?? "", {
            timeout: 5_000,
          })
          .toContain(outcome);
        // Only a refused share falls back, and the fallback gets the invite.
        expect(await a.page.evaluate(() => window.__copies)).toEqual(copied ? [url] : []);
        if (note) {
          await expect(a.page.locator(".pharos-invite-note")).toHaveText(note);
        } else {
          // The sheet showed what happened; the panel adds nothing.
          await expect(a.page.locator(".pharos-invite-note")).toHaveCount(0);
        }
      } catch (e) {
        throw new Error(`${e}\n${a.lines.join("\n")}`);
      }
    });
  }
});
