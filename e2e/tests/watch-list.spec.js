const { test, expect } = require("@playwright/test");

const LEAGUE = "/leagues/poe2/Fate%20of%20the%20Vaal";

// The watch list is the visitor's: it lives in localStorage and nowhere else.
test("watch, rename, reorder, compare and remove, all in the browser", async ({ page }) => {
  // Without anything watched, the explainer and the track form show.
  await page.goto("/");
  await expect(page.locator("#intro")).toBeVisible();
  await expect(page.locator("#watch")).toBeHidden();

  // Watch two searches from their pages.
  await page.goto(LEAGUE);
  for (const name of ["Mageblood", "Headhunter"]) {
    await page.getByRole("link", { name }).first().click();
    await expect(page.getByRole("heading", { level: 1, name })).toBeVisible();
    await page.getByRole("button", { name: "Watch", exact: true }).click();
    await expect(page.getByRole("button", { name: "Unwatch" })).toBeVisible();
    await page.goBack();
  }

  await page.goto("/");
  await expect(page.locator("#intro")).toBeHidden();
  const names = page.locator("#tiles .t-name");
  await expect(names).toHaveText(["Mageblood", "Headhunter"]);
  await expect(page.locator("#tiles .c-sp").first()).toBeVisible();

  // Reorder, then rename: both survive a reload.
  await page.locator("#tiles .tile").nth(1).getByRole("button", { name: /^Move .* up$/ }).click();
  await expect(names).toHaveText(["Headhunter", "Mageblood"]);
  page.once("dialog", (d) => d.accept("My helm"));
  await page.locator("#tiles .tile").first().getByRole("button", { name: /^Rename / }).click();
  await expect(names.first()).toHaveText("My helm");
  await page.reload();
  await expect(names).toHaveText(["My helm", "Mageblood"]);

  // Compare needs two selected.
  const compare = page.getByRole("button", { name: "Compare selected" });
  await expect(compare).toBeDisabled();
  await page.locator("#tiles .t-sel").nth(0).check();
  await page.locator("#tiles .t-sel").nth(1).check();
  await compare.click();
  await expect(page).toHaveURL(/\/compare\?ids=[0-9a-f]{32},[0-9a-f]{32}$/);
  await expect(page.locator(".c-leg").first()).toBeVisible();

  // Remove both: the explainer comes back.
  await page.goto("/");
  await page.getByRole("button", { name: /^Remove / }).first().click();
  await page.getByRole("button", { name: /^Remove / }).first().click();
  await expect(page.locator("#intro")).toBeVisible();
  await page.reload();
  await expect(page.locator("#watch")).toBeHidden();
});

test("a search page unwatches too", async ({ page }) => {
  await page.goto(LEAGUE);
  await page.getByRole("link", { name: "Divine Orb" }).first().click();
  await page.getByRole("button", { name: "Watch", exact: true }).click();
  await page.getByRole("button", { name: "Unwatch" }).click();
  await expect(page.getByRole("button", { name: "Watch", exact: true })).toBeVisible();
  await page.goto("/");
  await expect(page.locator("#watch")).toBeHidden();
});

test("tracking a search from the form lands on its page and watches it", async ({ page }) => {
  await page.goto("/");
  await page
    .getByLabel("Trade link or query JSON")
    .fill(
      "https://www.pathofexile.com/trade2/search/poe2/Fate%20of%20the%20Vaal?q=%7B%22query%22%3A%7B%22type%22%3A%22Kalandra%20Sword%22%7D%7D",
    );
  await page.getByRole("button", { name: "Track" }).click();
  await expect(page).toHaveURL(/\/s\/[0-9a-f]{32}$/);
  await expect(page.getByRole("heading", { level: 1, name: "Kalandra Sword" })).toBeVisible();
  // Added to the watch list on arrival; the flag is gone from the address.
  await expect(page.getByRole("button", { name: "Unwatch" })).toBeVisible();

  await page.goto("/");
  await expect(page.locator("#tiles .t-name")).toHaveText(["Kalandra Sword"]);
});

test("a rejected link keeps what was typed and says why", async ({ page }) => {
  await page.goto("/track");
  await page.getByLabel("Trade link or query JSON").fill("https://example.com/not-a-trade-link");
  await page.getByRole("button", { name: "Track" }).click();
  await expect(page.getByRole("alert")).toContainText("not a Path of Exile trade site search link");
  await expect(page.getByLabel("Trade link or query JSON")).toHaveValue(
    "https://example.com/not-a-trade-link",
  );
});

test("a failed submit does not make the next search page watch itself", async ({ page }) => {
  await page.goto("/track");
  await page.getByLabel("Trade link or query JSON").fill("https://example.com/nope");
  await page.getByRole("button", { name: "Track" }).click();
  await expect(page.getByRole("alert")).toBeVisible();
  await page.goto(LEAGUE);
  await page.getByRole("link", { name: "Divine Orb" }).first().click();
  await expect(page.getByRole("button", { name: "Watch", exact: true })).toBeVisible();
});

test("an old track flag does not watch either", async ({ page }) => {
  await page.goto("/");
  await page.evaluate(() => sessionStorage.setItem("ptt.new", String(Date.now() - 120000)));
  await page.goto(LEAGUE);
  await page.getByRole("link", { name: "Headhunter" }).first().click();
  await expect(page.getByRole("button", { name: "Watch", exact: true })).toBeVisible();
});

test("with storage blocked the list can't be saved and says so", async ({ page }) => {
  await page.addInitScript(() => {
    Storage.prototype.setItem = () => {
      throw new Error("blocked");
    };
  });
  await page.goto(LEAGUE);
  await page.getByRole("link", { name: "Divine Orb" }).first().click();
  await expect(page.locator("#no-storage")).toBeVisible();
  await expect(page.locator("#watch-btn")).toBeHidden();
  await page.goto("/");
  await expect(page.locator("#no-storage")).toBeVisible();
});

test("buttons name their search, and a rename keeps the names in step", async ({ page }) => {
  await page.goto(LEAGUE);
  await page.getByRole("link", { name: "Mageblood" }).first().click();
  await page.getByRole("button", { name: "Watch", exact: true }).click();
  await page.goto("/");
  await expect(page.getByRole("button", { name: "Remove Mageblood" })).toBeVisible();
  page.once("dialog", (d) => d.accept("Mirror"));
  await page.getByRole("button", { name: "Rename Mageblood" }).click();
  await expect(page.getByRole("button", { name: "Remove Mirror" })).toBeVisible();
  await page.getByRole("button", { name: "Remove Mirror" }).click();
});
