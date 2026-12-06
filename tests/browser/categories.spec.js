// /categories for staff: the list controls' New Category button
// (navigation-bar.js) opens the category editor, as Ember's
// createCategory transitions to newCategory.
const { test, expect, login, api } = require("./helpers");

test("New Category opens the new category page", async ({ page, context }) => {
  await login(context, "admin");
  await page.goto("/categories");
  await page.locator("#create-category").click();
  await expect(page).toHaveURL(/\/new-category/);
  await expect(page.locator(".edit-category-page input[name=name]")).toBeVisible();
});

test("the latest category and tag buttons filter and navigate after page swaps", async ({ page, context }) => {
  await login(context, "user1");
  const response = await context.request.get("/tags.json");
  expect(response.ok()).toBeTruthy();
  const tag = (await response.json()).tags.find((row) => row.count > 0);
  expect(tag).toBeTruthy();
  await page.goto("/latest");
  const categories = page.locator(".category-breadcrumb .category-drop").first();
  await categories.locator("summary").click();
  await expect(categories.getByRole("link", { name: "General", exact: true })).toBeVisible();
  await expect(categories.getByRole("link", { name: "Staff", exact: true })).toHaveCount(0);
  await categories.getByRole("searchbox").fill("no-such-category-for-browser-check");
  await expect(categories.getByRole("status")).toHaveText("No results");
  await categories.getByRole("searchbox").fill("General");
  await categories.getByRole("link", { name: "General", exact: true }).click();
  await expect(page).toHaveURL(/\/c\/general\/4/);
  // htmx replaces the controls, so the delegated listener must handle the
  // new category drop as well as the original one on /latest.
  await page.locator(".category-breadcrumb .category-drop").first().locator("summary").click();
  await page.locator(".category-breadcrumb").getByRole("link", { name: "All categories", exact: true }).click();
  await expect(page).toHaveURL(/\/latest$/);
  const tags = page.locator(".category-breadcrumb .tag-drop");
  await tags.locator("summary").click();
  await tags.getByRole("searchbox").fill(tag.name);
  await tags.getByRole("searchbox").press("Escape");
  await expect(tags).not.toHaveAttribute("open", "");
  await expect(tags.locator("summary")).toBeFocused();
  await tags.locator("summary").click();
  await tags.getByRole("link", { name: tag.name, exact: true }).click();
  await expect(page).toHaveURL(new RegExp("/tag/[^/]+/" + tag.id));
  await expect(page.locator(".topic-list-item").first()).toBeVisible();
});

test("a category menu reports a failed load and retries", async ({ page, context }) => {
  await login(context, "user1");
  await page.goto("/latest");
  let first = true;
  await page.route("**/site.json", async (route) => {
    if (first) {
      first = false;
      await route.fulfill({ status: 503, body: "temporarily unavailable" });
    } else {
      await route.continue();
    }
  });
  const categories = page.locator(".category-breadcrumb .category-drop").first();
  await categories.locator("summary").click();
  await expect(categories).toContainText("Could not load categories (503)");
  await categories.getByRole("button", { name: "Retry" }).click();
  await expect(categories.getByRole("link", { name: "General", exact: true })).toBeVisible();
});

// The boxes styles (categories-boxes.gjs, categories-boxes-with-topics.gjs),
// drawn with desktop_category_page_style set for the test and put back
// after it. Each box's tree is Ember's, the subcategory links hold their
// badges (an a inside an a, which the page moves in) and the boxes sit in
// the stylesheet's grid. BROWSER_TEST_SCREENSHOTS=dir saves the page.
async function withStyle(session, style, run) {
  const admin = await session("admin");
  const setting = (value) =>
    api(admin, "PUT", "/admin/site_settings/desktop_category_page_style", { desktop_category_page_style: value });
  await setting(style);
  try {
    await run();
  } finally {
    await setting("categories_and_latest_topics");
  }
}

async function screenshot(page, name) {
  const dir = process.env.BROWSER_TEST_SCREENSHOTS;
  if (dir) {
    await page.screenshot({ path: require("path").join(dir, `${name}.png`), fullPage: true });
  }
}

test("categories_boxes draws Ember's boxes", async ({ page, context, session }) => {
  await login(context, "user1");
  await withStyle(session, "categories_boxes", async () => {
    await page.goto("/categories");
    const section = page.locator("#list-area .contents > section.category-boxes");
    await expect(section).toHaveClass("category-boxes no-logos with-subcategories");
    await expect(page.locator(".categories-and-latest, .latest-topic-list")).toHaveCount(0);
    const general = section.locator("> .category-box.category-box-general");
    await expect(general).toHaveAttribute("data-url", "/c/general/4");
    await expect(general).toHaveAttribute("data-notification-level", "regular");
    await expect(general).toHaveAttribute("style", "--category-badge-color: #25AAE2;");
    await expect(general).toHaveCSS("border-left-color", "rgb(37, 170, 226)");
    const inner = general.locator("> .category-box-inner");
    await expect(inner.locator("> .category-logo")).toBeHidden();
    const details = inner.locator("> .category-details");
    const heading = details.locator("> .category-box-heading > a.parent-box-link[href='/c/general/4'] > h3");
    await expect(heading.locator("> .badge-category__wrapper > .badge-category > .badge-category__name")).toHaveText("General");
    await expect(details.locator("> .description > div > span")).toContainText("Create topics here");
    const sub = details.locator("> .subcategories > a.subcategory[href='/c/general/sub-general/34']");
    await expect(sub.locator("> a.badge-category__wrapper .badge-category__name")).toHaveText("Sub General");
    await expect(sub.locator("> a.badge-category__wrapper > .badge-category")).not.toHaveAttribute("data-parent-category-id", /./);
    // user1 muted Site Feedback: the box keeps its heading alone.
    const muted = section.locator("> .category-box.category-box-site-feedback");
    await expect(muted).toHaveClass("category category-box category-box-site-feedback muted");
    await expect(muted).toHaveAttribute("data-notification-level", "muted");
    await expect(muted.locator(".category-logo, .description, .subcategories")).toHaveCount(0);
    await expect(section).toHaveCSS("display", "grid");
    await screenshot(page, "categories-boxes");
    await heading.click();
    await expect(page).toHaveURL(/\/c\/general\/4$/);
  });
});

test("categories_boxes_with_topics draws Ember's boxes with their topics", async ({ page, context, session }) => {
  await login(context, "user1");
  await withStyle(session, "categories_boxes_with_topics", async () => {
    await page.goto("/categories");
    const section = page.locator("#list-area .contents > section.category-boxes-with-topics");
    await expect(section).toHaveClass("category-boxes-with-topics no-logos");
    const general = section.locator("> .category-box.category-box-general");
    await expect(general).not.toHaveAttribute("data-category-id", /./);
    const inner = general.locator("> .category-box-inner");
    await expect(inner.locator("> .category-box-heading > a.parent-box-link[href='/c/general/4'] > h3")).toContainText("General");
    const topics = inner.locator("> .featured-topics > ul > li[data-topic-id]");
    await expect(topics.first()).toBeVisible();
    const first = topics.first();
    await expect(first.locator("> svg.d-icon")).toHaveCount(1);
    await expect(first.locator("> a.title")).toHaveAttribute("href", /^\/t\/[^/]+\/\d+(\/\d+)?$/);
    const muted = section.locator("> .category-box.category-box-site-feedback.muted");
    await expect(muted.locator(".featured-topics")).toHaveCount(0);
    await screenshot(page, "categories-boxes-with-topics");
    const title = await first.locator("> a.title").textContent();
    await first.locator("> a.title").click();
    await expect(page.locator("#topic-title")).toContainText(title.trim());
  });
});

// The table styles (categories-only.gjs, categories-with-featured-topics.gjs,
// parent-category-row.gjs, topic-list/featured-topic.gjs): the categories
// table alone, then with each category's featured topics in a Latest
// column.
test("categories_only draws the table alone", async ({ page, context, session }) => {
  await login(context, "user1");
  await withStyle(session, "categories_only", async () => {
    await page.goto("/categories");
    const table = page.locator("#list-area .contents > table.category-list");
    await expect(table).toHaveClass("category-list");
    await expect(page.locator(".categories-and-latest, .latest-topic-list, th.latest, td.latest")).toHaveCount(0);
    const general = table.locator("> tbody > tr[data-category-id='4']");
    await expect(general.locator("> td.category > h3 > a.category-title-link[href='/c/general/4']")).toContainText("General");
    await expect(general.locator("> td.category")).toHaveCSS("border-left-color", "rgb(37, 170, 226)");
    await expect(general.locator("> td.topics > div[title]")).toBeVisible();
    // user1 muted Site Feedback: behind the muted toggle.
    const muted = page.locator("#list-area .contents > .muted-categories");
    await expect(muted.locator("> table.category-list.hidden tr[data-category-id='2']")).toHaveCount(1);
    await screenshot(page, "categories-only");
    await general.locator("a.category-title-link").click();
    await expect(page).toHaveURL(/\/c\/general\/4$/);
  });
});

test("categories_with_featured_topics draws each category's featured topics", async ({ page, context, session }) => {
  await login(context, "user1");
  await withStyle(session, "categories_with_featured_topics", async () => {
    await page.goto("/categories");
    const table = page.locator("#list-area .contents > div > table.category-list.with-topics");
    await expect(table.locator("> thead th")).toHaveText(["Category", "Topics", "Latest"]);
    const general = table.locator("> tbody > tr[data-category-id='4']");
    const topics = general.locator("> td.latest > .featured-topic.--glimmer[data-topic-id]");
    await expect(topics.first()).toBeVisible();
    const first = topics.first();
    await expect(first).toHaveCSS("display", "flex");
    await expect(first.locator("> span.topic-statuses")).toHaveCount(1);
    await expect(first.locator("> a.title")).toHaveAttribute("href", /^\/t\/[^/]+\/\d+(\/\d+)?$/);
    await expect(first.locator("> a.last-posted-at")).toHaveAttribute("href", /^\/t\/[^/]+\/\d+\/\d+$/);
    await expect(first.locator("> a.last-posted-at > span.relative-date")).not.toBeEmpty();
    // The muted table has the Latest column too.
    await expect(page.locator(".muted-categories table.with-topics th.latest")).toHaveCount(1);
    await screenshot(page, "categories-with-featured-topics");
    const title = await first.locator("> a.title").textContent();
    await first.locator("> a.title").click();
    await expect(page.locator("#topic-title")).toContainText(title.trim());
  });
});

// categories-and-top-topics.gjs: the table beside the top topics of
// top_page_default_timeframe.
test("categories_and_top_topics draws the table beside the top topics", async ({ page, context, session }) => {
  await login(context, "user1");
  await withStyle(session, "categories_and_top_topics", async () => {
    await page.goto("/categories");
    const wrapper = page.locator("#list-area .contents > .categories-and-top");
    await expect(wrapper).toHaveCSS("display", "flex");
    await expect(wrapper.locator("> .column.categories > table.category-list tr[data-category-id='4']")).toHaveCount(1);
    const top = wrapper.locator("> .column > .top-topic-list");
    await expect(top.locator("> .table-heading")).toHaveText("Top");
    await expect(page.locator(".latest-topic-list")).toHaveCount(0);
    await screenshot(page, "categories-and-top-topics");
    const more = top.locator("> .more-topics > a.btn");
    if ((await more.count()) > 0) {
      await expect(more).toHaveAttribute("href", "/top");
      await more.click();
      await expect(page).toHaveURL(/\/top$/);
    } else {
      await expect(top.locator("> .no-topics > h3")).toBeVisible();
    }
  });
});

// subcategories-with-featured-topics.gjs: a table for each category, its
// subcategories as rows (with their featured topics), or the category
// itself when it has none.
test("subcategories_with_featured_topics draws a table for each category", async ({ page, context, session }) => {
  await login(context, "user1");
  await withStyle(session, "subcategories_with_featured_topics", async () => {
    await page.goto("/categories");
    const tables = page.locator("#list-area .contents > div > table.category-list.subcategory-list.with-topics");
    await expect(tables.first()).toBeVisible();
    const general = tables.filter({ has: page.locator("th.parent-category a[href='/c/general/4']") });
    await expect(general).toHaveCount(1);
    const heading = general.locator("> thead > tr > th.parent-category");
    await expect(heading.locator("> h3")).toHaveCSS("display", "inline");
    await expect(heading.locator("> span.stat")).toHaveAttribute("title", /topic/);
    await expect(general.locator("> thead th")).toHaveText([/General/, "Topics", "Latest"]);
    const sub = general.locator("> tbody > tr[data-category-id='34']");
    await expect(sub.locator("a.category-title-link")).toHaveAttribute("href", "/c/general/sub-general/34");
    await expect(general.locator("> tbody > tr")).toHaveCount(1);
    await screenshot(page, "subcategories-with-featured-topics");
    await sub.locator("a.category-title-link").click();
    await expect(page).toHaveURL(/\/c\/general\/sub-general\/34$/);
  });
});
