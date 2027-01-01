// Text someone else wrote that the client puts into markup: a graph's
// SVG, a gallery caption and an MCP client's name are text or plain
// drawing there, never script (Rails' f60a6d36bac, 18144ba22d2 and
// fab5d433cab).
const { test, expect, login, topic, sql, label } = require("./helpers");

const SETTINGS = "'discourse_graphviz_enabled'";

test.beforeAll(() => {
  sql(`INSERT INTO site_settings (name, data_type, value, created_at, updated_at)
      VALUES ('discourse_graphviz_enabled', 5, 't', now(), now())
      ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, updated_at = now();`);
});

test.afterAll(() => {
  sql(`DELETE FROM site_settings WHERE name IN (${SETTINGS})`);
});

const ran = (page) => page.evaluate(() => window.injected);

test("a graph keeps only what a diagram is drawn with", async ({ page, context }) => {
  await login(context, "user1");
  // What Graphviz makes of a value it does not escape.
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="90pt" height="40pt" onload="window.injected=1">
    <!-- a > comment --><g class="graph"><title>G<b xmlns="http://www.w3.org/1999/xhtml">x</b></title>
    <a id="animated" xlink:href="https://example.com/"><set attributeName="href" to="java&#115;cript:window.injected=2"/><text onclick="window.injected=3">one</text></a>
    <a id="scripted" xlink:href=" javascript:window.injected=4"><text>two</text></a>
    <foreignObject><img xmlns="http://www.w3.org/1999/xhtml" src="x" onerror="window.injected=5"/></foreignObject>
    <style>* { display: none }</style><polygon fill="red" points="0,0 1,1 2,0"/></g></svg>`;
  await page.route("**/viz-3.0.1.js", (route) =>
    route.fulfill({
      contentType: "text/javascript",
      body: `window.vizRenderStringSync = function () { return ${JSON.stringify(svg)}; };`,
    })
  );
  const t = await topic(context, label("A graph with more in it"), `${label("See the graph")}\n\n[graphviz]\ndigraph { a -> b }\n[/graphviz]`);
  await page.goto(t.url);
  const graph = page.locator(".cooked .graphviz-diagram svg");
  await expect(graph.locator("polygon")).toHaveAttribute("fill", "red");
  await expect(graph.locator("#animated")).toHaveAttribute("xlink:href", "https://example.com/");
  await expect(graph.locator("text")).toHaveText(["one", "two"]);
  const left = await graph.evaluate((el) => ({
    elements: [...new Set([el, ...el.querySelectorAll("*")].map((e) => e.localName))].sort(),
    handlers: [el, ...el.querySelectorAll("*")].flatMap((e) => [...e.attributes]).filter((a) => /^on/i.test(a.name)).length,
  }));
  expect(left).toEqual({ elements: ["a", "g", "polygon", "svg", "text", "title"], handlers: 0 });
  await expect(graph.locator("#scripted")).toHaveCount(0);
  await graph.locator("text").nth(1).click({ force: true });
  expect(await ran(page)).toBeUndefined();
});

test("a gallery caption's details are text", async ({ page, context }) => {
  await login(context, "user1");
  const t = await topic(context, label("An image with details"), label("The image of this post is set below"));
  sql(
    `UPDATE posts SET cooked = :'p2' WHERE id = :'p1'`,
    t.posts[0],
    '<div class="lightbox-wrapper"><a class="lightbox" href="/images/emoji/twitter/heart.png" title="heart"><img src="/images/emoji/twitter/heart.png" width="72" height="72"><div class="meta"><span class="informations">&lt;img src=x onerror="window.injected=1"&gt;</span></div></a></div>'
  );
  await page.goto(t.url);
  await page.locator(".cooked a.lightbox").click();
  const details = page.locator(".pswp__caption-details");
  await expect(details).toHaveText('<img src=x onerror="window.injected=1">');
  await expect(details.locator("img")).toHaveCount(0);
  expect(await ran(page)).toBeUndefined();
});

test("an MCP client's name is text in the admin's dialogs", async ({ page, context }) => {
  const name = "<img src=x onerror=\"window.injected=1\">";
  sql(
    `INSERT INTO mcp_oauth_clients (id, client_id, name, registration_type, trust_state, redirect_uris, created_at, updated_at)
       VALUES (9701, 'injecting-client', :'p1', 'pre_registered', 'approved', '{https://client.example.com/callback}', now(), now());
     INSERT INTO mcp_oauth_authorizations (id, user_id, mcp_oauth_client_id, resource, status, consented_at, created_at, updated_at)
       VALUES (9702, 1, 9701, 'http://localhost/mcp', 'active', now(), now(), now());`,
    name
  );
  try {
    await login(context, "admin");
    for (const [tab, button] of [
      ["clients", ".admin-mcp__toggle-client-block"],
      ["authorizations", "td.--controls .btn-danger"],
    ]) {
      await page.goto(`/admin/config/mcp/${tab}`);
      await page.locator("tr", { hasText: "window.injected" }).locator(button).click();
      const body = page.locator(".dialog-body");
      await expect(body).toContainText(name);
      await expect(body.locator("img")).toHaveCount(0);
      expect(await ran(page)).toBeUndefined();
    }
  } finally {
    sql("DELETE FROM mcp_oauth_authorizations WHERE id = 9702; DELETE FROM mcp_oauth_clients WHERE id = 9701;");
  }
});
