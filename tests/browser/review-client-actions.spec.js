// The review queue's client actions and editing (review.js): silencing
// a flagged post's author from the agree menu and suspending a queued
// post's author from the reject menu, both in the penalty modal
// (penalize-user.js), which submits the penalty with the action;
// agreeing with a flag by editing the post in the composer, staying on
// /review; editing a queued topic's title, category and raw, and its tags (the
// composer's MiniTagChooser), in place (PUT /review/:id);
// a queued post's raw email (RawEmailModal). Each test penalizes or
// posts and flags as members of its own (helpers.js member()).
const { test, expect, login, api, topic, sql, label, member } = require("./helpers");

// A reply by a member of the test's own, flagged inappropriate by
// another. A flagger's agreed flags add to their next flag's score
// (ReviewableScore.user_accuracy_bonus), so a shared flagger's flag
// comes to hide the post on its own, and a hidden post's agree menu has
// no Edit post. `queue` is the review queue for the reply's topic: the
// whole queue shows ten at a time by score, ahead of which the other
// specs' reviewables pile up.
async function flaggedReply(session) {
  const author = member();
  const flagger = member();
  const user1 = await session("user1");
  const authorContext = await session(author.name);
  const marker = label("A reply to act on");
  const t = await topic(user1, label("Client actions topic"), label("A topic for the client actions spec"), [
    { context: authorContext, raw: marker },
  ]);
  const postId = t.posts[1];
  await api(await session(flagger.name), "POST", "/post_actions.json", {
    id: String(postId),
    post_action_type_id: "4",
    flag_topic: "false",
  });
  return { author, marker, postId, queue: `/review?topic_id=${t.id}` };
}

// A new topic by a member of the test's own, held by a watched word.
async function queuedTopic(context, session) {
  const author = member();
  const word = label("rcaword").replace(" ", "");
  await api(context, "POST", "/admin/customize/watched_words.json", { "words[]": word, action_key: "require_approval" });
  const authorContext = await session(author.name);
  const title = label("Held topic for the client actions spec");
  const held = await api(authorContext, "POST", "/posts.json", {
    title,
    raw: `This topic mentions ${word}, which needs approval.`,
    category: "4",
  });
  expect(held.action).toBe("enqueued");
  const [[id]] = sql(
    "SELECT id FROM reviewables WHERE type = 'ReviewableQueuedPost' AND target_created_by_id = :'p1'",
    author.id,
  );
  return { author, word, title, id };
}

// The penalty modal: a custom reason and the first of the "until"
// shortcuts, then its submit.
async function penalize(page, type, reason) {
  const modal = page.locator(`.d-modal.${type}-user-modal`);
  await expect(modal).toBeVisible();
  await modal.locator(`input.${type}-reason`).fill(reason);
  // A post's penalty would delete it by default: do nothing to it.
  const postAction = modal.locator(".penalty-post-controls details summary");
  if (await postAction.count()) {
    await postAction.click();
    await page.locator(".penalty-post-controls .select-kit-row", { hasText: /Do nothing/i }).click();
  }
  await modal.locator(`.future-date-input.${type}-until details summary`).click();
  await page.locator(`.future-date-input.${type}-until .select-kit-row`).first().click();
  await modal.locator(".perform-penalize").click();
  await expect(modal).toHaveCount(0);
}

test("silencing a flagged post's author from the agree menu", async ({ page, context, session }) => {
  const { author, marker, postId, queue } = await flaggedReply(session);
  await login(context, "admin");
  await page.goto(queue);
  const item = page.locator(".review-item.reviewable-flagged-post", { hasText: marker });
  await expect(item).toBeVisible();
  await item.locator("details summary", { hasText: /^\s*Yes/ }).first().click();
  await page.locator(".select-kit.is-expanded .select-kit-row", { hasText: /Silence user/ }).click();
  await penalize(page, "silence", label("Silenced from the queue"));

  // The flag agreed with the penalty, the silence logged for the review.
  await expect
    .poll(() => sql("SELECT status FROM reviewables WHERE target_type = 'Post' AND target_id = :'p1'", postId))
    .toEqual([["1"]]);
  await expect
    .poll(() => sql("SELECT silenced_till IS NOT NULL FROM users WHERE id = :'p1'", author.id))
    .toEqual([["t"]]);
  expect(
    sql(
      "SELECT count(*) FROM user_histories h JOIN reviewables r ON r.id = h.reviewable_id \
       WHERE h.target_user_id = :'p1' AND h.action = 30 AND r.target_id = :'p2'",
      author.id,
      postId,
    ),
  ).toEqual([["1"]]);
});

test("suspending a queued post's author from the reject menu", async ({ page, context, session }) => {
  await login(context, "admin");
  const queued = await queuedTopic(context, session);
  await page.goto("/review");
  const item = page.locator(`.review-item[data-reviewable-id="${queued.id}"]`);
  await expect(item).toBeVisible();
  await item.locator("details summary", { hasText: /^\s*Deny topic/ }).first().click();
  await page.locator(".select-kit.is-expanded .select-kit-row", { hasText: /Reject and suspend user/ }).click();
  await penalize(page, "suspend", label("Suspended from the queue"));

  await expect.poll(() => sql("SELECT status FROM reviewables WHERE id = :'p1'", queued.id)).toEqual([["2"]]);
  await expect
    .poll(() => sql("SELECT suspended_till IS NOT NULL FROM users WHERE id = :'p1'", queued.author.id))
    .toEqual([["t"]]);
  await expect(item.locator(".review-item__status.--problem-confirmed")).toBeVisible();
});

test("cancelling the penalty modal performs nothing", async ({ page, context, session }) => {
  const { author, marker, postId, queue } = await flaggedReply(session);
  await login(context, "admin");
  await page.goto(queue);
  const item = page.locator(".review-item.reviewable-flagged-post", { hasText: marker });
  await item.locator("details summary", { hasText: /^\s*Yes/ }).first().click();
  await page.locator(".select-kit.is-expanded .select-kit-row", { hasText: /Suspend user/ }).click();
  const modal = page.locator(".d-modal.suspend-user-modal");
  await expect(modal).toBeVisible();
  await modal.locator(".d-modal-cancel").click();
  await expect(modal).toHaveCount(0);
  expect(sql("SELECT status FROM reviewables WHERE target_type = 'Post' AND target_id = :'p1'", postId)).toEqual([
    ["0"],
  ]);
  expect(sql("SELECT suspended_till IS NULL FROM users WHERE id = :'p1'", author.id)).toEqual([["t"]]);
});

test("agreeing with a flag by editing the post in the composer", async ({ page, context, session }) => {
  const { marker, postId, queue } = await flaggedReply(session);
  await login(context, "admin");
  await page.goto(queue);
  const item = page.locator(".review-item.reviewable-flagged-post", { hasText: marker });
  await item.locator("details summary", { hasText: /^\s*Yes/ }).first().click();
  await page.locator(".select-kit.is-expanded .select-kit-row", { hasText: /Edit post/ }).click();

  const composer = page.locator("#reply-control.open");
  await expect(composer).toBeVisible();
  const textarea = composer.locator(".d-editor-input");
  await expect(textarea).toHaveValue(marker);
  const edited = label("Edited from the review queue");
  await textarea.fill(edited);
  await composer.locator(".save-or-cancel .create").click();
  await expect(page.locator("#reply-control.open")).toHaveCount(0);

  // Saved, then agreed with; the page stays the queue.
  await expect.poll(() => sql("SELECT raw FROM posts WHERE id = :'p1'", postId)).toEqual([[edited]]);
  await expect
    .poll(() => sql("SELECT status FROM reviewables WHERE target_type = 'Post' AND target_id = :'p1'", postId))
    .toEqual([["1"]]);
  await expect(page).toHaveURL(/\/review/);
});

test("editing a queued topic's title, category and raw in place", async ({ page, context, session }) => {
  await login(context, "admin");
  const queued = await queuedTopic(context, session);
  await page.goto("/review");
  const item = page.locator(`.review-item[data-reviewable-id="${queued.id}"]`);
  await expect(item).toBeVisible();

  // Cancel puts the reviewable back as it was.
  await item.locator("button.reviewable-action.edit").click();
  await expect(item.locator(".review-item__aside-title")).toHaveText("Editing post…");
  await expect(item.locator(".editable-fields")).toBeVisible();
  await item.locator("button.cancel-edit").click();
  await expect(item.locator(".editable-fields")).toHaveCount(0);
  await expect(item.locator(".review-item__post")).toContainText(queued.word);
  await expect(item.locator("button.reviewable-action.edit")).toBeVisible();

  await item.locator("button.reviewable-action.edit").click();
  const fields = item.locator(".editable-fields");
  const title = label("An edited queued title");
  await fields.locator('div[class="editable-field payload.title"] input.reviewable-input-text').fill(title);
  await fields.locator('div[class="editable-field payload.title"] input.reviewable-input-text').blur();
  await fields.locator(".editable-field.category-id details.category-chooser summary").click();
  await fields.locator('.editable-field.category-id .category-row[data-name="Site Feedback"]').click();
  await expect(fields.locator(".editable-field.category-id summary")).toHaveAttribute("data-value", "2");
  const raw = label("An edited queued body with **bold**");
  const editor = fields.locator('div[class="editable-field payload.raw"] .d-editor-input');
  await editor.fill(raw);
  await expect(fields.locator('div[class="editable-field payload.raw"] .d-editor-preview strong')).toHaveText("bold");
  await item.locator("button.save-edit").click();

  await expect(item.locator(".editable-fields")).toHaveCount(0);
  await expect(item).toContainText(title);
  await expect(item.locator(".review-item__post")).toContainText("An edited queued body with");
  expect(
    sql(
      "SELECT payload->>'title', payload->>'raw', category_id FROM reviewables WHERE id = :'p1'",
      queued.id,
    ),
  ).toEqual([[title, raw, "2"]]);
  expect(
    sql(
      "SELECT count(*) FROM reviewable_histories WHERE reviewable_id = :'p1' AND reviewable_history_type = 2",
      queued.id,
    ),
  ).toEqual([["1"]]);
});

test("editing a queued topic's tags in place", async ({ page, context, session }) => {
  await login(context, "admin");
  const queued = await queuedTopic(context, session);
  sql(
    "UPDATE reviewables SET payload = payload::jsonb || '{\"tags\": [\"howto\"]}'::jsonb WHERE id = :'p1'",
    queued.id,
  );
  await page.goto("/review");
  const item = page.locator(`.review-item[data-reviewable-id="${queued.id}"]`);
  await expect(item.locator(".list-tags .discourse-tag")).toHaveText(["howto"]);

  await item.locator("button.reviewable-action.edit").click();
  const field = item.locator('div[class="editable-field payload.tags"] details.mini-tag-chooser');
  await expect(field.locator("summary .formatted-selection")).toHaveText("howto");
  // tagCategoryId: the reviewable's category.
  await expect(field).toHaveAttribute("category-id", "4");

  // Add guide from the search, scoped to the category.
  const search = page.waitForRequest(
    (r) => r.url().includes("/tags/filter/search") && new URL(r.url()).searchParams.get("categoryId") === "4",
  );
  await field.locator("summary").click();
  await search;
  await field.locator(".filter-input").fill("guide");
  await field.locator('.select-kit-row[data-name="guide"]').click();
  await expect(field.locator("summary .formatted-selection")).toHaveText("howto, guide");

  // Remove howto from the selection.
  await field.locator('.selected-choice[data-name="howto"]').click();
  await expect(field.locator("summary .formatted-selection")).toHaveText("guide");
  await expect(field.locator(".selected-choice")).toHaveCount(1);
  await field.locator(".filter-input").press("Escape");
  await expect(field).not.toHaveAttribute("open", "");

  await item.locator("button.save-edit").click();
  await expect(item.locator(".editable-fields")).toHaveCount(0);
  await expect(item.locator(".list-tags .discourse-tag")).toHaveText(["guide"]);
  // MiniTagChooser's items, as Ember sends them.
  expect(
    sql(
      "SELECT jsonb_path_query_array(payload::jsonb->'tags', '$[*].name')::text, \
              jsonb_path_query_array(payload::jsonb->'tags', '$[*].id')::text \
         FROM reviewables WHERE id = :'p1'",
      queued.id,
    ),
  ).toEqual([['["guide"]', "[2]"]]);

  // Saved: the tags shown after a reload and in the editor again.
  await page.reload();
  await expect(item.locator(".list-tags .discourse-tag")).toHaveText(["guide"]);
  await item.locator("button.reviewable-action.edit").click();
  await expect(field.locator("summary .formatted-selection")).toHaveText("guide");
});

test("a queued post by email shows its raw email", async ({ page, context, session }) => {
  await login(context, "admin");
  const queued = await queuedTopic(context, session);
  const rawEmail = `From: ${queued.author.name}@example.com\nSubject: ${queued.title}\n\nSent by email.`;
  sql(
    "UPDATE reviewables SET payload = payload::jsonb || jsonb_build_object('via_email', true, 'raw_email', :'p2'::text) \
     WHERE id = :'p1'",
    queued.id,
    rawEmail,
  );
  await page.goto("/review");
  const item = page.locator(`.review-item[data-reviewable-id="${queued.id}"]`);
  await item.locator("a.show-raw-email").click();
  const modal = page.locator(".d-modal.incoming-email-modal");
  await expect(modal.locator(".d-modal__title")).toContainText("Incoming email");
  await expect(modal.locator('[role="tab"]')).toHaveText(["Raw"]);
  await expect(modal.locator('[role="tab"][aria-selected="true"]')).toHaveText("Raw");
  await expect(modal.locator("textarea.incoming-email-raw[readonly]")).toHaveValue(rawEmail);
  // A queued message has no post: its download has no post id, and there
  // is no HTML preview.
  const [download] = await Promise.all([
    page.waitForEvent("download"),
    modal.locator('button[data-email-action="download"]').click(),
  ]);
  expect(download.suggestedFilename()).toBe("incoming-email.eml");
  await expect(modal.locator("a[target='_blank']")).toHaveCount(0);
});

test("a queued post by email without its source says so", async ({ page, context, session }) => {
  await login(context, "admin");
  const queued = await queuedTopic(context, session);
  sql(
    "UPDATE reviewables SET payload = payload::jsonb || jsonb_build_object('via_email', true) WHERE id = :'p1'",
    queued.id,
  );
  await page.goto("/review");
  const item = page.locator(`.review-item[data-reviewable-id="${queued.id}"]`);
  await item.locator("a.show-raw-email").click();
  const modal = page.locator(".d-modal.incoming-email-modal");
  await expect(modal.locator(".d-modal__body")).toHaveText("Not available!");
  await expect(modal.locator(".incoming-email-modal__toolbar")).toHaveCount(0);
});
