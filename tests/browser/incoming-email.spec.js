// RawEmailModal (static/js/raw-email.js, components/modal/raw-email.gjs)
// from a post's via-email button: the message's formats as core tabs (Raw
// and Text selectable, HTML in a sandboxed frame on the protected preview),
// the .eml download, Open HTML, the narrow toolbar's actions menu, and the
// loading error; the bare icon for those outside
// view_raw_email_allowed_groups.
const { test, expect, login, topic, sql, label } = require("./helpers");

const PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

const RAW = [
  "From: Sender <sender@example.com>",
  "To: team@example.com",
  "Subject: Incoming",
  'Content-Type: multipart/related; boundary="b1"',
  "",
  "--b1",
  'Content-Type: multipart/alternative; boundary="b2"',
  "",
  "--b2",
  "Content-Type: text/plain; charset=UTF-8",
  "",
  "Received by email as text.",
  "--b2",
  "Content-Type: text/html; charset=UTF-8",
  "",
  '<p>Received by email as HTML.</p><img alt="map" src="cid:map@example.test"><img alt="pixel" src="https://tracker.example.com/p.gif">',
  "--b2--",
  "--b1",
  "Content-Type: image/png",
  "Content-ID: <map@example.test>",
  "Content-Transfer-Encoding: base64",
  "",
  PNG,
  "--b1--",
].join("\r\n");

// A reply posted by email, with the raw message stored on it.
async function emailedPost(session) {
  const t = await topic(await session("user1"), label("Incoming email"), label("A topic with a reply by email"), [
    { context: await session("user0"), raw: label("The reply that came by email") },
  ]);
  const post = t.posts[1];
  sql("UPDATE posts SET via_email = TRUE, raw_email = :'p2' WHERE id = :'p1'", post, RAW);
  return { ...t, post };
}

async function openViewer(page, t) {
  await page.goto(t.url);
  const button = page.locator(`article[data-post-id="${t.post}"] .topic-meta-data button.post-info.via-email.raw-email`);
  await expect(button).toHaveAttribute("aria-label", "View incoming email");
  await expect(button).toHaveAttribute("aria-haspopup", "dialog");
  await button.click();
  const modal = page.locator(".d-modal.incoming-email-modal");
  await expect(modal.locator(".d-modal__title-text")).toHaveText("Incoming email");
  return modal;
}

test("the viewer shows the message source, the text part and the HTML preview", async ({ page, context, session }) => {
  const t = await emailedPost(session);
  await login(context, "admin");
  const modal = await openViewer(page, t);

  await expect(modal.locator(".modal-close")).toBeFocused();
  await expect(modal.locator(".d-modal__body")).toHaveClass(/incoming-email-modal__body/);
  const tablist = modal.locator('[role="tablist"]');
  await expect(tablist).toHaveAttribute("aria-label", "Email format");
  await expect(tablist.locator('[role="tab"]')).toHaveText(["Raw", "Text", "HTML"]);
  await expect(modal.locator('[role="tab"][aria-selected="true"]')).toHaveText("Raw");
  const source = modal.locator('[role="tabpanel"] textarea.incoming-email-raw[readonly]');
  await expect(source).toHaveValue(RAW.replace(/\r\n/g, "\n"));

  await modal.locator('[data-d-tab="text_part"]').click();
  await expect(source).toHaveValue("Received by email as text.");

  // The arrow keys move between the tabs, activating them.
  await modal.locator('[data-d-tab="text_part"]').focus();
  await page.keyboard.press("ArrowRight");
  await expect(modal.locator('[data-d-tab="html_part"]')).toBeFocused();
  await expect(modal.locator('[role="tab"][aria-selected="true"]')).toHaveText("HTML");

  const preview = `/posts/${t.post}/raw-email/preview`;
  const frame = modal.locator("iframe.incoming-email-html-part");
  await expect(frame).toHaveAttribute("sandbox", "");
  await expect(frame).toHaveAttribute("src", preview);
  await expect(modal.locator('a[data-email-action="open-html"]')).toHaveAttribute("href", preview);
  await expect(modal.locator('a[data-email-action="open-html"]')).toHaveAttribute("target", "_blank");

  // The preview inlines the embedded image and leaves the remote one,
  // which its policy blocks.
  const body = page.frameLocator("iframe.incoming-email-html-part").locator("body");
  await expect(body).toContainText("Received by email as HTML.");
  await expect(body).toHaveAttribute("tabindex", "0");
  await expect(body.locator('img[alt="map"]')).toHaveAttribute("src", `data:image/png;base64,${PNG}`);
  await expect(body.locator('img[alt="pixel"]')).toHaveAttribute("src", "https://tracker.example.com/p.gif");

  const response = await context.request.get(preview);
  expect(response.status()).toBe(200);
  expect(response.headers()["content-security-policy"]).toContain("img-src data:");
  expect(response.headers()["referrer-policy"]).toBe("no-referrer");
});

test("the viewer downloads the original message as .eml", async ({ page, context, session }) => {
  const t = await emailedPost(session);
  await login(context, "admin");
  const modal = await openViewer(page, t);
  const [download] = await Promise.all([
    page.waitForEvent("download"),
    modal.locator('button[data-email-action="download"]').click(),
  ]);
  expect(download.suggestedFilename()).toBe(`incoming-email-${t.post}.eml`);
  const stream = await download.createReadStream();
  const chunks = [];
  for await (const chunk of stream) {
    chunks.push(chunk);
  }
  expect(Buffer.concat(chunks).toString("utf8")).toBe(RAW);
});

test("a narrow toolbar groups the HTML actions in a menu", async ({ page, context, session }) => {
  const t = await emailedPost(session);
  await login(context, "admin");
  await page.setViewportSize({ width: 420, height: 800 });
  const modal = await openViewer(page, t);

  const trigger = modal.locator('[data-trigger][data-identifier="incoming-email-actions"]');
  // Raw has one action: the download, icon only, without a menu.
  await expect(modal.locator('button[data-email-action="download"]')).toHaveAttribute("title", "Download (.eml)");
  await expect(modal.locator('button[data-email-action="download"] .d-button-label')).toHaveCount(0);
  await expect(trigger).toHaveCount(0);

  await modal.locator('[data-d-tab="html_part"]').click();
  await expect(trigger).toBeVisible();
  await trigger.click();
  const menu = modal.locator(".d-modal__float-outlet .dropdown-menu");
  await expect(menu.locator('button[data-email-action="download"]')).toHaveText("Download (.eml)");
  await expect(menu.locator('a[data-email-action="open-html"]')).toHaveAttribute(
    "href",
    `/posts/${t.post}/raw-email/preview`,
  );
  const [download] = await Promise.all([page.waitForEvent("download"), menu.locator("button").click()]);
  expect(download.suggestedFilename()).toBe(`incoming-email-${t.post}.eml`);
  await expect(menu).toHaveCount(0);
});

test("a failed load shows the error rather than a missing email", async ({ page, context, session }) => {
  const t = await emailedPost(session);
  await login(context, "admin");
  await page.route("**/raw-email.json", (route) =>
    route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ errors: ["Service unavailable"] }) }),
  );
  const modal = await openViewer(page, t);
  await expect(modal.locator('[role="alert"]')).toContainText("Service unavailable");
  await expect(modal.locator(".d-modal__body")).not.toContainText("Not available!");
});

test("those outside view_raw_email_allowed_groups see the bare icon", async ({ page, context, session }) => {
  const t = await emailedPost(session);
  await login(context, "user2");
  await page.goto(t.url);
  const info = page.locator(`article[data-post-id="${t.post}"] .topic-meta-data .post-info.via-email`);
  await expect(info).toHaveAttribute("title", "this post arrived via email");
  await expect(info).toHaveJSProperty("tagName", "SPAN");
  await expect(page.locator(".post-info.raw-email")).toHaveCount(0);
  const response = await context.request.get(`/posts/${t.post}/raw-email.json`);
  expect(response.status()).toBe(403);
});
