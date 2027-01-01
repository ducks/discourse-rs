// A bot's admin and moderator roles on its admin page (AdminBotRoleRow
// and GrantBotRole in static/js/admin-user.js): moderation granted for a
// time, changed and revoked at once; admin waits for an emailed link.
// Each change reloads the page, whose buttons do nothing before its scripts
// have run: wait for the load, not only for the new text.
const { test, expect, login, sql, label } = require("./helpers");

test("grant, change and revoke a bot's roles", async ({ page, context }) => {
  const name = `bot_${Date.now().toString(36)}${test.info().workerIndex}`;
  const [[id]] = sql(
    "WITH bot AS (INSERT INTO users (id, username, username_lower, name, trust_level, active, approved, interactive_bot, created_at, updated_at) \
       SELECT LEAST(min(id), -9000) - 1, :'p1', :'p1', :'p2', 1, true, true, true, now(), now() FROM users RETURNING id), \
     stat AS (INSERT INTO user_stats (user_id, new_since) SELECT id, now() FROM bot) \
     INSERT INTO user_emails (user_id, email, \"primary\", created_at, updated_at) \
       SELECT id, :'p1' || '@does-not-exist.invalid', true, now(), now() FROM bot RETURNING user_id",
    name,
    label("Role bot")
  );
  await login(context, "admin");
  await page.goto(`/admin/users/${id}/${name}`);

  const moderator = page.locator('.admin-bot-role[data-role="moderator"]');
  const admin = page.locator('.admin-bot-role[data-role="admin"]');
  const modal = page.locator(".grant-bot-role-modal");
  await expect(moderator.locator(".value")).toHaveText("No");

  // A custom end must be in the future.
  await moderator.locator(".bot-role-actions__grant").click();
  await expect(modal.locator('input[value="week"]')).toBeChecked();
  await modal.locator('input[value="custom"]').check();
  await modal.locator('[name="ends_at"]').fill("2001-01-01T10:00");
  await modal.locator("[type=submit]").click();
  await expect(modal.locator(".form-kit__errors")).toBeVisible();
  await modal.locator('[name="ends_at"]').fill("2199-01-02T10:00");
  await modal.locator("[type=submit]").click();
  await expect(moderator.locator(".value")).toContainText("Until Jan 2, 2199");
  await expect(moderator.locator(".controls")).toContainText("Granted by @admin");
  await page.waitForLoadState("load");

  // The change starts from what the role has.
  await moderator.locator(".bot-role-actions__change").click();
  await expect(modal.locator('input[value="custom"]')).toBeChecked();
  await expect(modal.locator('[name="ends_at"]')).toHaveValue("2199-01-02T10:00");
  await modal.locator('input[value="forever"]').check();
  await expect(modal.locator(".grant-bot-role-modal__forever")).toBeVisible();
  await modal.locator("[type=submit]").click();
  await expect(moderator.locator(".value")).toContainText("No expiry");
  await page.waitForLoadState("load");

  await moderator.locator(".bot-role-actions__revoke").click();
  await expect(moderator.locator(".value")).toHaveText("No");
  await page.waitForLoadState("load");

  // Admin: nothing changes until the emailed link is confirmed.
  await admin.locator(".bot-role-actions__grant").click();
  await modal.locator("[type=submit]").click();
  await expect(page.locator(".dialog-body")).toContainText("We've sent you an email");
  await page.reload();
  await expect(admin.locator(".value")).toContainText("Waiting for email confirmation");
  const [[token]] = sql(
    "SELECT value FROM discourse_rs.cached_values WHERE key = 'bot-admin-confirmation:' || :'p1'",
    id
  );
  await page.goto(`/u/confirm-bot-admin/${token}`);
  await page.locator('#simple-container input[type="submit"]').click();
  await expect(page.locator("#simple-container")).toContainText(`${name} now has admin access.`);
  await page.locator("#simple-container a.btn-primary").click();
  await expect(admin.locator(".value")).toContainText("Until");
  await page.waitForLoadState("load");
  await admin.locator(".bot-role-actions__revoke").click();
  await expect(admin.locator(".value")).toHaveText("No");
});
