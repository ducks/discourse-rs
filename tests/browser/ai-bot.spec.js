// discourse-ai's bot in a message (static/js/discourse-ai-bot.js): its
// reply arrives on the open page with the agent's name on it, one under
// way can be stopped, and Retry has it written again. The model is the
// `fake` provider, which answers with its stock showcase at once, so what a
// reply looks like while it is written is shown from an event of the page's
// stream.
// Then its conversations page and sidebar panel (static/js/
// ai-conversations.js), here because specs in other files run beside these
// and would share the site settings: asking from the page opens the
// conversation, the panel lists the conversations by date and stars them,
// the pickers remember the agent and the model, and a visitor's draft waits
// for them to log in.
const { test, expect, login, api, sql, label, member } = require("./helpers");

const BOT = -9501;
const AGENT = 9501;
const MODEL = 9501;
const PAGE = "/discourse-ai/ai-bot/conversations";
const NAMES =
  "'discourse_ai_enabled', 'ai_bot_enabled', 'ai_bot_allowed_groups', 'ai_bot_enabled_llms', 'ai_bot_add_to_header', 'ai_default_llm_model'";

function bot(id, username, agent, name) {
  return `
    INSERT INTO users (id, username, username_lower, trust_level, active, approved, interactive_bot, created_at, updated_at)
      VALUES (${id}, '${username}', '${username}', 4, true, true, true, now(), now())
      ON CONFLICT DO NOTHING;
    INSERT INTO user_emails (user_id, email, normalized_email, "primary", created_at, updated_at)
      VALUES (${id}, '${username}@example.invalid', '${username}@example.invalid', true, now(), now())
      ON CONFLICT DO NOTHING;
    INSERT INTO user_options (user_id) VALUES (${id})
      ON CONFLICT DO NOTHING;
    INSERT INTO user_profiles (user_id) VALUES (${id})
      ON CONFLICT DO NOTHING;
    INSERT INTO user_stats (user_id, new_since) VALUES (${id}, now())
      ON CONFLICT DO NOTHING;
    INSERT INTO ai_agents (id, name, description, system_prompt, allowed_group_ids, enabled, tools, allow_personal_messages, user_id, created_at, updated_at)
      VALUES (${agent}, '${name}', 'Helps', 'You help.', '{10}', true, '[]', true, ${id}, now(), now())
      ON CONFLICT DO NOTHING;`;
}

test.beforeAll(() => {
  sql(`${bot(BOT, "spec_bot", AGENT, "Spec Helper")}${bot(BOT - 1, "spec_poet", AGENT + 1, "Spec Poet")}
    INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, url, api_key, provider_params, created_at, updated_at)
      VALUES (${MODEL}, 'Fake', 'fake', 'fake', 'DiscourseAi::Tokenizer::OpenAiTokenizer', 32000, 'fake', 'sk', '{}', now(), now()),
        (${MODEL + 1}, 'Fake Two', 'fake', 'fake', 'DiscourseAi::Tokenizer::OpenAiTokenizer', 32000, 'fake', 'sk', '{}', now(), now())
      ON CONFLICT DO NOTHING;
    INSERT INTO site_settings (name, data_type, value, created_at, updated_at) VALUES
      ('discourse_ai_enabled', 5, 't', now(), now()),
      ('ai_bot_enabled', 5, 't', now(), now()),
      ('ai_bot_allowed_groups', 20, '4|10', now(), now()),
      ('ai_bot_enabled_llms', 8, '${MODEL}|${MODEL + 1}', now(), now()),
      ('ai_bot_add_to_header', 5, 't', now(), now()),
      ('ai_default_llm_model', 7, '${MODEL}', now(), now())
    ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value;
  `);
});

test.afterAll(() => {
  sql(`DELETE FROM site_settings WHERE name IN (${NAMES})`);
});

async function ask(context) {
  const post = await api(context, "POST", "/posts.json", {
    title: label("A question for the bot"),
    raw: `${label("What do you make of this")}, then?`,
    archetype: "private_message",
    target_recipients: "spec_bot",
  });
  return `/t/${post.topic_slug}/${post.topic_id}`;
}

// The answer is written, and nothing still to come would redraw it.
async function settled(path) {
  const topic = path.split("/").pop();
  await expect
    .poll(
      () =>
        sql(
          `SELECT (SELECT count(*) FROM posts WHERE topic_id = :'p1'::int AND post_number = 2 AND raw <> ''),
            (SELECT count(*) FROM discourse_rs.jobs WHERE failed_at IS NULL AND run_at <= now() + interval '10 seconds'
              AND (args->>'topic_id' = :'p1'
                OR args->>'post_id' IN (SELECT id::text FROM posts WHERE topic_id = :'p1'::int)))`,
          topic
        )[0].join("/"),
      { timeout: 30_000 }
    )
    .toBe("1/0");
  return path;
}

function answer(page, number = 2) {
  return page.locator(`article#post_${number}`);
}

test("a reply arrives on the open page, by the agent's name", async ({ page, context }) => {
  await login(context, member().name);
  await page.goto(await ask(context));
  const reply = answer(page);
  await expect(reply.locator(".cooked h1")).toHaveText("Discourse Markdown Styles Showcase");
  await expect(reply.locator(".names .agent-flair a")).toHaveText("Spec Helper");
  await expect(reply).not.toHaveClass(/streaming/);
  await expect(reply.locator("button.ai-retry-streaming")).toBeVisible();
  await expect(answer(page, 1).locator("button.ai-retry-streaming")).toHaveCount(0);

  // A follow up is answered on the page too.
  await api(context, "POST", "/posts.json", {
    topic_id: new URL(page.url()).pathname.split("/")[3],
    raw: `${label("And what else")} could it say?`,
  });
  await expect(answer(page, 4).locator(".cooked h1")).toBeVisible();
});

test("what is under way is shown, and can be stopped", async ({ page, context }) => {
  await login(context, member().name);
  // An update of the real reply would redraw what is shown here.
  await page.goto(await settled(await ask(context)));
  const reply = answer(page);
  await expect(reply.locator(".cooked h1")).toBeVisible();

  const say = (cooked, done = false) =>
    reply.evaluate(
      (el, data) => {
        const event = { type: "ai-bot", data: JSON.stringify({ post_id: el.dataset.postId, ...data }) };
        document.body.dispatchEvent(
          new CustomEvent("htmx:sseBeforeMessage", { bubbles: true, cancelable: true, detail: event }),
        );
      },
      { cooked, done },
    );
  const thinking = "<details class='ai-thinking'><summary>Thinking</summary><p>Hm.</p></details>";
  await say(`${thinking}<p>So</p>`);
  await expect(reply).toHaveClass(/streaming/);
  await expect(reply.locator(".cooked .progress-dot")).toHaveCount(1);
  await expect(reply.locator("button.ai-retry-streaming")).toBeHidden();

  // What the reader opened stays open as more is written.
  await reply.locator("details.ai-details > summary").click();
  await say(`${thinking}<p>So far</p>`);
  await expect(reply.locator(".cooked > p")).toHaveText("So far");
  await expect(reply.locator("details.ai-details")).toHaveAttribute("open", "");

  const stopped = page.waitForResponse((r) => r.url().includes("/stop-streaming"));
  await reply.locator("button.ai-cancel-streaming").click();
  expect((await stopped).status()).toBe(200);
  await expect(reply).not.toHaveClass(/streaming/);
  await expect(reply.locator(".cooked .progress-dot")).toHaveCount(0);
  await expect(reply.locator("button.ai-retry-streaming")).toBeVisible();
});

test("Retry has the reply written again", async ({ page, context }) => {
  await login(context, member().name);
  await page.goto(await ask(context));
  const reply = answer(page);
  await expect(reply.locator(".cooked h1")).toBeVisible();
  const id = Number(await reply.getAttribute("data-post-id"));
  // Out of the way, so that only a new answer brings the heading back.
  await reply.locator(".cooked").evaluate((el) => {
    el.innerHTML = "<p>Gone</p>";
  });
  await reply.locator("button.ai-retry-streaming").click();
  await expect(reply.locator(".cooked h1")).toBeVisible();
  expect(Number(await reply.getAttribute("data-post-id"))).toBe(id);
  await expect(answer(page, 3)).toHaveCount(0);
});

const input = (page) => page.locator("#ai-bot-conversations-input");
const section = (page, name) => page.locator(`.ai-conversations-panel [data-section-name="${name}"]`);

async function start(context, raw) {
  return api(context, "POST", `${PAGE}.json`, {
    raw,
    target_username: "spec_bot",
    ai_agent_id: "9501",
    ai_llm_model_id: "9501",
  });
}

test("a question opens its conversation, listed in the panel", async ({ page, context }) => {
  await login(context, member().name);
  await page.goto(PAGE);
  await expect(input(page)).toBeFocused();
  await expect(page.locator(".ai-bot-sidebar-empty-state")).toHaveText("Bot conversation history will appear here.");

  await input(page).fill("Hi");
  await input(page).press("Enter");
  await expect(page.locator("#dialog-holder")).toContainText("Message must be");
  await page.locator("#dialog-holder .btn-primary").click();
  await expect(input(page)).toBeFocused();

  const question = label("What do you make of this");
  await input(page).fill(question);
  await input(page).press("Shift+Enter");
  await expect(input(page)).toHaveValue(`${question}\n`);
  await input(page).press("Enter");
  await expect(page).toHaveURL(/\/t\/[^/]+\/\d+/);
  await expect(page.locator("#post_1 .cooked")).toContainText(question);
  const id = new URL(page.url()).pathname.split("/")[3];
  await expect(section(page, "today").locator(`.ai-conversation-${id}`)).toHaveClass(/active/);

  // New Question goes back to the page.
  await page.locator(".ai-new-question-button").click();
  await expect(input(page)).toBeFocused();
});

test("the agent and the model are chosen, remembered and in the url", async ({ page, context }) => {
  await login(context, member().name);
  await page.goto(PAGE);
  const agents = page.locator(".agent-llm-selector__agent-dropdown");
  const models = page.locator(".agent-llm-selector__llm-dropdown");
  await agents.locator("summary").click();
  await agents.locator(".select-kit-row", { hasText: "Spec Poet" }).click();
  await expect(agents).not.toHaveAttribute("open", "");
  await models.locator("summary").click();
  await models.locator(".select-kit-row", { hasText: "Fake Two" }).click();
  await expect(page).toHaveURL(/llm=fake-two&agent=spec-poet|agent=spec-poet&llm=fake-two/);

  await page.goto(PAGE);
  await expect(agents.locator("summary")).toContainText("Spec Poet");
  await expect(models.locator("summary")).toContainText("Fake Two");
  const sent = page.waitForRequest((r) => r.method() === "POST" && r.url().includes("/conversations.json"));
  await input(page).fill(label("A question for the poet"));
  await page.locator(".ai-conversation-submit").click();
  const form = new URLSearchParams((await sent).postData());
  expect(form.get("target_username")).toBe("spec_poet");
  expect(form.get("ai_llm_model_id")).toBe("9502");
  await expect(page).toHaveURL(/\/t\//);

  await page.goto(`${PAGE}?agent=spec-helper&llm=fake`);
  await expect(agents.locator("summary")).toContainText("Spec Helper");
  await expect(models.locator("summary")).toContainText("Fake");
});

test("conversations are grouped by date and starred from their menu", async ({ page, context }) => {
  await login(context, member().name);
  const recent = await start(context, label("A question of today for you"));
  const older = await start(context, label("A question of last week for you"));
  const oldest = await start(context, label("A question of last year for you"));
  const ids = [older.topic_id, oldest.topic_id].map(String);
  // Once answered, so no reply bumps them again.
  await expect
    .poll(() => sql("SELECT count(*) FROM posts WHERE topic_id IN (:'p1'::int, :'p2'::int) AND post_number = 2 AND raw <> ''", ...ids)[0][0], {
      timeout: 30_000,
    })
    .toBe("2");
  sql("UPDATE topics SET last_posted_at = now() - interval '5 days' WHERE id = :'p1'::int", ids[0]);
  sql("UPDATE topics SET last_posted_at = now() - interval '400 days' WHERE id = :'p1'::int", ids[1]);

  await page.goto(PAGE);
  await expect(section(page, "today").locator(`.ai-conversation-${recent.topic_id}`)).toBeVisible();
  await expect(section(page, "last-7-days").locator(`.ai-conversation-${ids[0]}`)).toBeVisible();
  const headers = page.locator(".ai-conversations-panel .sidebar-section-header-text");
  await expect(headers).toHaveText(["Today", "Last 7 days", /\S/]);
  await expect(section(page, "starred-conversations")).toHaveCount(0);

  const link = page.locator(`.ai-conversation-${ids[0]}`);
  const star = page.locator(".ai-conversation-sidebar-link-menu__star-conversation");
  const toggle = async (text) => {
    await link.hover();
    await link.locator(".sidebar-section-hover-button").click();
    await expect(star).toHaveText(text);
    const saved = page.waitForResponse((r) => r.url().includes("/starred.json"));
    await star.click();
    expect((await saved).status()).toBe(200);
  };
  await toggle("Star conversation");
  await expect(section(page, "starred-conversations").locator(`.ai-conversation-${ids[0]}`)).toBeVisible();
  await expect(section(page, "last-7-days")).toHaveCount(0);
  await toggle("Unstar conversation");
  await expect(section(page, "starred-conversations")).toHaveCount(0);
  await expect(section(page, "last-7-days")).toBeVisible();

  await link.hover();
  await link.locator(".sidebar-section-hover-button").click();
  await expect(star).toHaveCount(1);

  // A title from the bot.
  await page.evaluate((id) => {
    const detail = { type: "ai-title", data: JSON.stringify({ topic_id: id, title: "A <better> title" }) };
    document.body.dispatchEvent(new CustomEvent("htmx:sseBeforeMessage", { bubbles: true, cancelable: true, detail }));
  }, older.topic_id);
  // The open menu keeps its place until it is closed.
  await expect(star).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(star).toHaveCount(0);
  await expect(link).toHaveText("A <better> title");
});

test("someone is invited from the conversation's map", async ({ page, context }) => {
  const [host, guest] = [member(), member()];
  await login(context, host.name);
  const post = await start(context, label("Who else should see this"));
  await page.goto(`/t/${post.topic_slug}/${post.topic_id}`);
  const people = page.locator(".topic-map.--op .ai-conversation__participants");
  await expect(people.locator(".trigger-user-card")).toHaveCount(2);

  await people.locator(".ai-conversations__invite-button").click();
  const modal = page.locator(".add-pm-participants");
  await expect(modal).toContainText("Invite to AI conversation");
  await modal.locator(".email-group-user-chooser summary").click();
  await modal.locator(".filter-input").fill(guest.name);
  await modal.locator(".select-kit-row", { hasText: guest.name }).first().click();
  await modal.locator(".send-invite").click();
  await expect(modal).toHaveCount(0);
  await expect(people.locator(".trigger-user-card")).toHaveCount(3);

  await people.locator(`a[title="${guest.name}"]`).click();
  await expect(page.locator("#user-card")).toContainText(guest.name);
  await expect(page).toHaveURL(new RegExp(`/${post.topic_id}`));
});

test("the header icon leads in, and back to the page before", async ({ page, context }) => {
  await login(context, member().name);
  await page.goto("/categories");
  const button = page.locator(".d-header .ai-bot-button");
  await button.click();
  await expect(page).toHaveURL(new RegExp(PAGE));
  await expect(page.locator(".ai-conversations-panel")).toBeVisible();
  await expect(button).toHaveAttribute("title", "exit AI bot");
  // The script that knows the page before arrives after the icon does.
  await expect(button).toHaveAttribute("href", "/categories");
  await button.click();
  await expect(page).toHaveURL(/\/categories$/);
  await expect(page.locator(".ai-conversations-panel")).toHaveCount(0);
  await expect(page.locator("body")).not.toHaveClass(/has-ai-conversations-sidebar/);
});

test("a file goes with the question", async ({ page, context }) => {
  await login(context, member().name);
  await page.goto(PAGE);
  await expect(input(page)).toBeEnabled();
  await page.locator("#ai-bot-file-uploader").setInputFiles({
    name: "pixel.png",
    mimeType: "image/png",
    buffer: Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=",
      "base64",
    ),
  });
  await expect(page.locator(".ai-bot-upload:not(.ai-bot-upload--in-progress)")).toContainText("pixel.png");
  const sent = page.waitForRequest((r) => r.method() === "POST" && r.url().includes("/conversations.json"));
  await input(page).fill(label("What is in this picture"));
  await input(page).press("Enter");
  expect(new URLSearchParams((await sent).postData()).get("raw")).toMatch(/\n\n!\[pixel\|1x1\]\(upload:\/\//);
});

test("a visitor's draft waits for them to log in", async ({ page, context }) => {
  await page.goto(PAGE);
  await expect(page.locator(".ai-bot-conversations.--preview")).toBeVisible();
  await input(page).fill("What I wanted to know");
  await input(page).press("Enter");
  await expect(page).toHaveURL(/\/login/);

  await login(context, member().name);
  await page.goto(PAGE);
  await expect(input(page)).toHaveValue("What I wanted to know");
  await page.reload();
  await expect(input(page)).toHaveValue("");
});
