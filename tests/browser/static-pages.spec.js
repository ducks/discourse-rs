// The guidelines page (static#show) draws its topic's post as a post
// (65909b5c110): the body is .cooked, so the post typography applies and
// faqs.scss's list spacing is left to the page's own lists.
const { test, expect } = require("./helpers");

test("the guidelines body takes post formatting, not the body page's list spacing", async ({ page }) => {
  await page.goto("/guidelines");
  const cooked = page.locator(".body-page .cooked[itemprop='mainContentOfPage']");
  await expect(cooked).toBeVisible();
  await expect(cooked.locator("h1, h2").first()).toBeVisible();

  const styles = await page.evaluate(() => {
    function list(parent) {
      const ul = document.createElement("ul");
      const li = document.createElement("li");
      li.textContent = "item";
      ul.appendChild(li);
      parent.appendChild(ul);
      const out = {
        ulMarginLeft: getComputedStyle(ul).marginLeft,
        liMarginBottom: getComputedStyle(li).marginBottom,
      };
      ul.remove();
      return out;
    }
    const body = document.querySelector(".body-page");
    return {
      inCooked: list(body.querySelector(".cooked")),
      outside: list(body),
    };
  });
  expect(styles.outside).toEqual({ ulMarginLeft: "40px", liMarginBottom: "8px" });
  expect(styles.inCooked.ulMarginLeft).not.toBe("40px");
  expect(styles.inCooked.liMarginBottom).not.toBe("8px");
});
