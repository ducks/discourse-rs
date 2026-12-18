// Demo steps 17 to 19: a member flags a post from the flag modal
// (flag-modal.js); the staff's review count; /review's actions
// (review.js): a note on the item, agreeing with the flag from its
// action menu, and approving a post a watched word held for approval.
// Each test posts and flags as members of its own (helpers.js member()):
// a shared flagger's agreed flags add to their next flag's score until
// it hides the post on its own, and the whole queue shows ten at a time
// by score, so each reads the queue filtered to its own topic or author.
const { test, expect, login, api, topic, sql, label, member } = require("./helpers");

test("a flag from the post menu, then a note and agreeing with it in /review", async ({ page, context, session }) => {
  const user1 = await session("user1");
  const author = await session(member().name);
  const marker = label("A reply to flag");
  const t = await topic(user1, label("Review queue topic"), label("A topic for the review spec"), [
    { context: author, raw: marker },
  ]);
  const flagged = t.posts[1];

  // A member flags the reply as inappropriate.
  const flaggerContext = await session(member().name);
  const flagger = await flaggerContext.newPage();
  await flagger.goto(t.url);
  const post = flagger.locator(`article[data-post-id="${flagged}"]`);
  await post.locator(".post-action-menu__show-more").click();
  await post.locator(".post-action-menu__flag").click();
  const modal = flagger.locator(".d-modal .flag-modal-body");
  await modal.locator("#radio_inappropriate").check();
  await flagger.locator(".flag-modal__create-flag").click();
  await expect(modal).toHaveCount(0);
  await expect
    .poll(() =>
      sql(
        "SELECT r.type, r.status FROM reviewables r WHERE r.target_type = 'Post' AND r.target_id = :'p1'",
        flagged,
      ),
    )
    .toEqual([["ReviewableFlaggedPost", "0"]]);

  // The admin: the count in the sidebar, the item in /review.
  await login(context, "admin");
  await page.goto("/latest");
  const reviewLink = page.locator("#d-sidebar a[href='/review']");
  await expect(reviewLink.locator(".sidebar-section-link-content-badge")).toBeVisible();
  await reviewLink.click();
  await expect(page).toHaveURL(/\/review/);
  // The queue for the topic: the whole queue's first ten by score may be
  // other specs'.
  await page.goto(`/review?topic_id=${t.id}`);
  const item = page.locator(".review-item.reviewable-flagged-post", { hasText: marker });
  await expect(item).toBeVisible();

  const note = label("Note from the browser suite");
  await item.locator(".reviewable-note-form__textarea").fill(note);
  await item.locator("button", { hasText: /^\s*Add note/ }).click();
  await expect(item.locator(".reviewable-timeline", { hasText: note })).toBeVisible();
  expect(
    sql(
      "SELECT n.content FROM reviewable_notes n JOIN reviewables r ON r.id = n.reviewable_id WHERE r.target_id = :'p1'",
      flagged,
    ),
  ).toEqual([[note]]);

  await item.locator("details summary", { hasText: /^\s*Yes/ }).first().click();
  await page.locator(".select-kit.is-expanded .select-kit-row", { hasText: /Agree with flag/i }).first().click();
  await expect(item.locator("*", { hasText: /^\s*Problem confirmed\s*$/ }).first()).toBeVisible();
  await expect
    .poll(() => sql("SELECT status FROM reviewables WHERE target_type = 'Post' AND target_id = :'p1'", flagged))
    .toEqual([["1"]]);
});

test("a post a watched word held is approved from /review", async ({ page, context, session }) => {
  await login(context, "admin");
  const word = label("rhword").replace(" ", "");
  await api(context, "POST", "/admin/customize/watched_words.json", { "words[]": word, action_key: "require_approval" });

  const author = member();
  const title = label("Held topic for the review spec");
  const held = await api(await session(author.name), "POST", "/posts.json", {
    title,
    raw: `This post mentions ${word}, which needs approval.`,
    category: "4",
  });
  expect(held.action).toBe("enqueued");

  await page.goto(`/review?username=${author.name}`);
  const item = page.locator(".review-item.reviewable-queued-post", { hasText: word });
  await expect(item).toBeVisible();
  await item.locator("button.approve-post").click();
  await expect(item.locator(".review-item__status.--no-problem-found")).toBeVisible();
  await expect
    .poll(() => sql("SELECT t.title, p.post_number FROM topics t JOIN posts p ON p.topic_id = t.id WHERE t.title = :'p1'", title))
    .toEqual([[title, "1"]]);
});

// e64fae23784: the Reason filter keeps the score type the URL sent, and
// its combo box is filterable.
test("the Reason filter shows the score type sent and filters its rows", async ({ page, context }) => {
  await login(context, "admin");
  const spam = sql("SELECT id FROM post_action_types WHERE name_key = 'spam'")[0][0];
  await page.goto(`/review?score_type=${spam}`);
  await page.locator(".reviewable-filters .expand-secondary-filters").click();
  const reason = page.locator(".reviewable-filter", { has: page.locator(".filter-label", { hasText: /^Reason$/ }) });
  const combo = reason.locator("details.combo-box");
  await expect(combo.locator("summary")).toHaveAttribute("data-value", spam);
  await expect(combo.locator(".select-kit-selected-name .name")).toHaveText("Spam");

  await combo.locator("summary").click();
  const input = combo.locator(".select-kit-filter .filter-input");
  await expect(input).toBeFocused();
  await input.fill("spa");
  const visible = combo.locator(".select-kit-row:not([hidden])");
  await expect(visible.filter({ hasText: /^Spam$/ })).toHaveCount(1);
  await expect(visible.filter({ hasText: /^Off-Topic$/ })).toHaveCount(0);
  await expect(combo.locator(".results-count")).toBeVisible();
  await input.fill("zzzz-no-such-reason");
  await expect(combo.locator(".no-content")).toHaveText("No matches found");
});
