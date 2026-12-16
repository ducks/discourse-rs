// The documentation plugin: a category's sidebar index shown as the docs
// panel on the category and its topics (docs-sidebar.js filters it), and
// the category editor's sidebar structure tab (doc-index-editor.js)
// saving an index with the category.
const { test, expect, login, api, label } = require("./helpers");

// The index editor is a Beta upcoming change, on unless an admin opts out.
async function enable(admin) {
  await api(admin, "PUT", "/admin/site_settings/documentation_enabled", {
    documentation_enabled: "true",
  });
}

// Off again after each test: the plugin is off by default for the other specs.
test.afterEach(async ({ session }) => {
  const admin = await session("admin");
  await api(admin, "PUT", "/admin/site_settings/documentation_enabled", {
    documentation_enabled: "false",
  });
});

// A category of its own with two topics, so other specs never see its
// docs panel.
async function docsCategory(admin) {
  const name = label("Docs");
  const { category } = await api(admin, "POST", "/categories.json", {
    name,
    color: "0088CC",
    text_color: "FFFFFF",
  });
  const topics = [];
  for (const title of ["Install guide", "Upgrade guide"]) {
    const post = await api(admin, "POST", "/posts.json", {
      title: label(title),
      raw: label("How to do it, step by step"),
      category: String(category.id),
    });
    topics.push({ id: post.topic_id, slug: post.topic_slug });
  }
  return { ...category, topics };
}

async function putJson(admin, url, data) {
  const csrf = await admin.request.get("/session/csrf.json", {
    headers: { "X-Requested-With": "XMLHttpRequest" },
  });
  const token = (await csrf.json()).csrf;
  const res = await admin.request.put(url, {
    headers: { "X-CSRF-Token": token, "X-Requested-With": "XMLHttpRequest", Accept: "application/json" },
    data,
  });
  expect(res.ok(), await res.text()).toBeTruthy();
}

test("a documentation category's index is the sidebar on the category and its topics", async ({
  page,
  context,
  session,
}) => {
  const admin = await session("admin");
  await enable(admin);
  const category = await docsCategory(admin);
  const [install, upgrade] = category.topics;
  await putJson(admin, `/documentation/indexes/${category.id}.json`, {
    sections: [
      { title: "", links: [{ href: `/t/${install.slug}/${install.id}`, topic_id: install.id }] },
      {
        title: "Guides",
        links: [
          { title: "Upgrading", href: `/t/${upgrade.slug}/${upgrade.id}`, topic_id: upgrade.id },
          { title: "Website", href: "https://example.com/docs" },
        ],
      },
    ],
  });

  await login(context, "user1");
  await page.goto(`/c/${category.slug}/${category.id}`);
  const panel = page.locator("#d-sidebar .discourse-docs-sidebar-panel");
  await expect(panel).toBeVisible();
  await expect(panel.locator(".sidebar-sections__back-to-forum")).toBeVisible();
  await expect(panel.locator(".sidebar-section-header-text")).toHaveText(["Guides"]);
  await expect(panel.locator(".docs-sidebar-nav-link")).toHaveCount(3);
  await expect(panel.getByRole("link", { name: "Upgrading" })).toBeVisible();

  // The filter keeps the matching links and the sections holding them.
  await panel.locator(".sidebar-filter__input").fill("web");
  await expect(panel.getByRole("link", { name: "Website" })).toBeVisible();
  await expect(panel.getByRole("link", { name: "Upgrading" })).toBeHidden();
  await panel.locator(".sidebar-filter__input").fill("no such page");
  await expect(panel.locator(".docs-sidebar-no-results")).toBeVisible();
  await expect(panel.locator(".docs-sidebar-suggested-category-search")).toBeVisible();
  await panel.locator(".sidebar-filter__input").fill("");

  // The topic's page keeps the panel, its link the current one.
  await panel.getByRole("link", { name: "Upgrading" }).click();
  await expect(page).toHaveURL(new RegExp(`/t/${upgrade.slug}/${upgrade.id}`));
  const topicPanel = page.locator("#d-sidebar .discourse-docs-sidebar-panel");
  await expect(topicPanel.locator(".docs-sidebar-nav-link.active")).toHaveText("Upgrading");

  // Other categories keep the forum's sidebar.
  await page.goto("/c/general/4");
  await expect(page.locator("#d-sidebar .discourse-docs-sidebar-panel")).toHaveCount(0);
});

test("the category editor's sidebar structure tab saves the index", async ({ page, context, session }) => {
  const admin = await session("admin");
  await enable(admin);
  const category = await docsCategory(admin);
  const [install] = category.topics;
  await putJson(admin, `/categories/${category.id}.json`, { category_types: ["documentation"] });

  await login(context, "admin");
  await page.goto(`/c/${category.slug}/edit/documentation`);
  const tab = page.locator(".doc-category-index-tab");
  await expect(tab).toBeVisible();
  await expect(tab.locator(".doc-index-mode-selector__select")).toHaveValue("direct");

  await tab.getByRole("button", { name: "Add section" }).click();
  const section = tab.locator(".doc-category-index-editor__section").first();
  await section.locator(".doc-category-index-editor__section-title").fill("Getting started");
  await section.locator(".doc-category-index-editor__topic-input").fill(String(install.id));
  await section.getByRole("button", { name: "Topic" }).click();
  await expect(section.locator(".doc-category-index-editor__link-href")).toHaveValue(
    `/t/${install.slug}/${install.id}`
  );

  // A saved sidebar reloads the editor.
  const saved = page.waitForResponse(
    (r) => r.request().method() === "PUT" && r.url().includes(`/categories/${category.id}.json`)
  );
  const reloaded = page.waitForEvent("load");
  await page.locator("#save-category").click();
  expect((await saved).ok()).toBeTruthy();
  await reloaded;
  await page.goto(`/c/${category.slug}/${category.id}`);
  const panel = page.locator("#d-sidebar .discourse-docs-sidebar-panel");
  await expect(panel.locator(".sidebar-section-header-text")).toHaveText(["Getting started"]);
  await expect(panel.locator(".docs-sidebar-nav-link")).toHaveCount(1);
});
