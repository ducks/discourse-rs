// A long topic's live stream (Discourse.reconnectLive): it opens without
// the posts below, and once the reader has loaded them to the end, new
// replies are appended and the loaded posts' changes redrawn.
const { test, expect, login, api, topic, sql, label } = require("./helpers");

test("a reply arrives live once the posts below are loaded", async ({ page, context, session }) => {
  const author = await session("user1");
  const long = await topic(author, label("Long live topic"), label("The first post of a long topic"));
  // Posts 2 to 30, more than the first page's 20.
  sql(
    `INSERT INTO posts (user_id, topic_id, post_number, sort_order, raw, cooked, created_at, updated_at, last_version_at)
     SELECT p.user_id, p.topic_id, n, n, 'Filler post ' || n, '<p>Filler post ' || n || '</p>', now(), now(), now()
     FROM posts p, generate_series(2, 30) n WHERE p.id = :'p1'`,
    long.posts[0],
  );
  sql("UPDATE topics SET highest_post_number = 30, posts_count = 30 WHERE id = :'p1'", long.id);

  await login(context, "admin");
  await page.goto(long.url);
  await expect(page.locator("#post_1")).toBeVisible();
  await expect(page.locator("#post_30")).toHaveCount(0);
  await expect(page.locator('[sse-connect*="/live?"]')).not.toHaveAttribute("sse-connect", /tail=1/);

  await page.locator("#posts > .load-more-sentinel").last().scrollIntoViewIfNeeded();
  await expect(page.locator("#post_30")).toHaveCount(1);
  await expect(page.locator('[sse-connect*="/live?"]')).toHaveAttribute("sse-connect", /tail=1/);

  const raw = label("A reply while the page is open");
  const reply = await api(author, "POST", "/posts.json", { topic_id: String(long.id), raw });
  await expect(page.locator(`#post_${reply.post_number}`)).toContainText(raw);

  const edited = label("An edited reply");
  await api(author, "PUT", `/posts/${reply.id}.json`, { "post[raw]": edited });
  await expect(page.locator(`#post_${reply.post_number}`)).toContainText(edited);
});
