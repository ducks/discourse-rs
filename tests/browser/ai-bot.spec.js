// discourse-ai's bot in a message (static/js/discourse-ai-bot.js): its
// reply arrives on the open page with the agent's name on it, one under
// way can be stopped, and Retry has it written again. The model is the
// `fake` provider, which answers with its stock showcase at once, so what a
// reply looks like while it is written is shown from an event of the page's
// stream.
const { test, expect, login, api, sql, label, member } = require("./helpers");

const BOT = -9501;
const AGENT = 9501;
const MODEL = 9501;
const NAMES = "'discourse_ai_enabled', 'ai_bot_enabled', 'ai_bot_allowed_groups', 'ai_default_llm_model'";

test.beforeAll(() => {
  sql(`
    INSERT INTO users (id, username, username_lower, trust_level, active, approved, interactive_bot, created_at, updated_at)
      VALUES (${BOT}, 'spec_bot', 'spec_bot', 4, true, true, true, now(), now())
      ON CONFLICT DO NOTHING;
    INSERT INTO user_emails (user_id, email, normalized_email, "primary", created_at, updated_at)
      VALUES (${BOT}, 'spec_bot@example.invalid', 'spec_bot@example.invalid', true, now(), now())
      ON CONFLICT DO NOTHING;
    INSERT INTO user_options (user_id) VALUES (${BOT})
      ON CONFLICT DO NOTHING;
    INSERT INTO user_profiles (user_id) VALUES (${BOT})
      ON CONFLICT DO NOTHING;
    INSERT INTO user_stats (user_id, new_since) VALUES (${BOT}, now())
      ON CONFLICT DO NOTHING;
    INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, url, api_key, provider_params, created_at, updated_at)
      VALUES (${MODEL}, 'Fake', 'fake', 'fake', 'DiscourseAi::Tokenizer::OpenAiTokenizer', 32000, 'fake', 'sk', '{}', now(), now())
      ON CONFLICT DO NOTHING;
    INSERT INTO ai_agents (id, name, description, system_prompt, allowed_group_ids, enabled, tools, allow_personal_messages, user_id, created_at, updated_at)
      VALUES (${AGENT}, 'Spec Helper', 'Helps', 'You help.', '{10}', true, '[]', true, ${BOT}, now(), now())
      ON CONFLICT DO NOTHING;
    INSERT INTO site_settings (name, data_type, value, created_at, updated_at) VALUES
      ('discourse_ai_enabled', 5, 't', now(), now()),
      ('ai_bot_enabled', 5, 't', now(), now()),
      ('ai_bot_allowed_groups', 20, '10', now(), now()),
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
