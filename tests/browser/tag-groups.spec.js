// The tag groups pages (src/tags/groups_view.rs, static/js/tag-groups.js):
// a new group with a typed tag (TagChooser's allowAny), saved, edited to
// be usable only by a group, then deleted.
const { test, expect, login, label } = require("./helpers");

test("a tag group is created, restricted to a group and deleted", async ({ page, context }) => {
  await login(context, "admin");
  const name = label("Group");
  const tag = label("tg").replace(/\s+/g, "-").toLowerCase();

  await page.goto("/tag_groups/new");
  await expect(page.locator(".tag-group-content h3")).toHaveText("Create new group");
  await page.locator(".group-name input[name=name]").fill(name);

  const tags = page.locator('details[data-field="tags"]');
  await tags.locator("summary").click();
  await tags.locator(".filter-input").fill(tag);
  await tags.locator(`.select-kit-row[data-name="${tag}"]`).click();
  await expect(tags.locator("summary")).toHaveAttribute("data-name", tag);
  await page.locator("body").click({ position: { x: 1, y: 1 } });

  await page.locator("[data-tag-group-save]").click();
  await expect(page).toHaveURL(/\/tag_groups$/);
  const link = page.locator(".tag-groups-sidebar a", { hasText: name });
  await expect(link).toBeVisible();

  await link.click();
  await expect(page.locator(".tag-group-content h3")).toHaveText("Edit tag group");
  await expect(page.locator('details[data-field="tags"] summary')).toHaveAttribute("data-name", tag);
  await expect(page.locator("#public-permission")).toBeChecked();

  // Usable only by staff: the first GroupChooser, mirrored by the second.
  await page.locator("#visible-permission").check();
  const choosers = page.locator("details[data-group-ids]");
  await choosers.first().locator("summary").click();
  await choosers.first().locator(".filter-input").fill("staff");
  await choosers.first().locator('.select-kit-row[data-name="staff"]').click();
  await expect(choosers.nth(1).locator("summary")).toHaveAttribute("data-name", "staff");
  await page.locator("body").click({ position: { x: 1, y: 1 } });
  const saved = page.waitForResponse((r) => r.request().method() === "PUT" && r.url().includes("/tag_groups/"));
  await page.locator("[data-tag-group-save]").click();
  const json = await (await saved).json();
  expect(json.tag_group.permissions).toEqual({ 0: 3, 3: 1 });

  await page.reload();
  await expect(page.locator("#visible-permission")).toBeChecked();
  await page.locator("[data-tag-group-delete]").click();
  await page.locator(".dialog-footer .btn-primary").click();
  await expect(page).toHaveURL(/\/tag_groups$/);
  await expect(page.locator(".tag-groups-sidebar a", { hasText: name })).toHaveCount(0);
});

test("an empty name is refused before saving", async ({ page, context }) => {
  await login(context, "admin");
  await page.goto("/tag_groups/new");
  await page.locator(".group-name input[name=name]").fill("");
  await page.locator("[data-tag-group-save]").click();
  await expect(page.locator(".dialog-body")).toContainText("Make sure the tag group name is not empty");
});

// The search an opened picker makes is held until the typed one is drawn.
async function lateSearchIsDropped(page, path, field, makesRow) {
  const tag = label("tg").replace(/\s+/g, "-").toLowerCase();
  let release;
  const held = new Promise((resolve) => (release = resolve));
  await page.route(/\/tags\/filter\/search\.json\?q=&/, async (route) => {
    await held;
    await route.continue();
  });

  await page.goto(path);
  const tags = page.locator(field);
  const first = page.waitForRequest(/\/tags\/filter\/search\.json\?q=&/);
  await tags.locator("summary").click();
  await first;
  await tags.locator(".filter-input").fill(makesRow ? tag : "howto");
  const row = tags.locator(makesRow ? `.select-kit-row[data-name="${tag}"]` : ".select-kit-row");
  await expect(row).toHaveCount(1);
  await expect(row).toContainText(makesRow ? tag : "howto");

  const late = page.waitForResponse(/\/tags\/filter\/search\.json\?q=&/);
  release();
  await (await late).finished();
  await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 200)));
  await expect(row).toHaveCount(1);
}

test("a tag search answered late doesn't draw over the one typed since", async ({ page, context }) => {
  await login(context, "admin");
  await lateSearchIsDropped(page, "/tag_groups/new", 'details[data-field="tags"]', true);
});

test("nor in the watched words' tag picker", async ({ page, context }) => {
  await login(context, "admin");
  await lateSearchIsDropped(page, "/admin/customize/watched_words/action/tag", "details#watched-tag", false);
});
