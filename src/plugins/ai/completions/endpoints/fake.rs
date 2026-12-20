//! `DiscourseAi::Completions::Endpoints::Fake` (endpoints/fake.rb): the
//! provider `fake`, offered outside production, answers every prompt with
//! its stock Markdown showcase, streamed in ten chunks split at random.
//!
//! Rails sleeps 0 to 5 seconds between the chunks outside tests (`delays`)
//! to look like a slow provider; the port streams them at once, as Rails'
//! tests and the write recordings (scripts/record_writes.rb) have it. The
//! class-level test hooks (`fake_content=`, `last_call`) belong to Rails'
//! specs and are not ported. Structured output arrives with the features
//! that ask for it.

use rand::seq::SliceRandom;

use super::super::partials::{Output, Partial};

/// `Fake::STOCK_CONTENT`
pub const STOCK_CONTENT: &str = r#"# Discourse Markdown Styles Showcase

Welcome to the **Discourse Markdown Styles Showcase**! This _post_ is designed to demonstrate a wide range of Markdown capabilities available in Discourse.

## Lists and Emphasis

- **Bold Text**: To emphasize a point, you can use bold text.
- _Italic Text_: To subtly highlight text, italics are perfect.
- ~~Strikethrough~~: Sometimes, marking text as obsolete requires a strikethrough.

> **Note**: Combining these _styles_ can **_really_** make your text stand out!

1. First item
2. Second item
    * Nested bullet
    * Another nested bullet
3. Third item

## Links and Images

You can easily add [links](https://meta.discourse.org) to your posts. For adding images, use this syntax:

![Discourse Logo](https://meta.discourse.org/images/discourse-logo.svg)

## Code and Quotes

Inline `code` is used for mentioning small code snippets like `let x = 10;`. For larger blocks of code, fenced code blocks are used:

```javascript
function greet() {
    console.log("Hello, Discourse Community!");
}
greet();
```

> Blockquotes can be very effective for highlighting user comments or important sections from cited sources. They stand out visually and offer great readability.

## Tables and Horizontal Rules

Creating tables in Markdown is straightforward:

| Header 1 | Header 2 | Header 3 |
| ---------|:--------:| --------:|
| Row 1, Col 1 | Centered | Right-aligned |
| Row 2, Col 1 | **Bold** | _Italic_ |
| Row 3, Col 1 | `Inline Code` | [Link](https://meta.discourse.org) |

To separate content sections:

---

## Final Thoughts

Congratulations, you've now seen a small sample of what Discourse's Markdown can do! For more intricate formatting, consider exploring the advanced styling options. Remember that the key to great formatting is not just the available tools, but also the **clarity** and **readability** it brings to your readers.
"#;

/// `Fake.chunk_count`
const CHUNK_COUNT: usize = 10;

/// `Fake#perform_completion!` for a text prompt: the stock content,
/// handed to `partial` in chunks when the caller streams.
pub fn perform_completion(partial: Option<&mut (dyn FnMut(&Partial) + Send)>) -> Output {
    let content = STOCK_CONTENT;
    if let Some(partial) = partial {
        for chunk in chunks(content, &mut rand::thread_rng()) {
            partial(&Partial::Text(chunk.to_string()));
        }
    }
    Output(vec![Partial::Text(content.to_string())])
}

/// `(1...content.length).to_a.sample(chunk_count - 1).sort`: the content
/// cut at that many distinct random character offsets.
fn chunks<'a>(content: &'a str, rng: &mut impl rand::Rng) -> Vec<&'a str> {
    let boundaries: Vec<usize> = content.char_indices().map(|(i, _)| i).skip(1).collect();
    let mut cuts: Vec<usize> = boundaries
        .choose_multiple(rng, CHUNK_COUNT - 1)
        .copied()
        .collect();
    cuts.sort_unstable();
    let mut out = Vec::with_capacity(CHUNK_COUNT);
    let mut start = 0;
    for cut in cuts.into_iter().chain(std::iter::once(content.len())) {
        out.push(&content[start..cut]);
        start = cut;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_the_stock_content_in_ten_chunks() {
        let mut parts = Vec::new();
        let full = perform_completion(Some(&mut |p: &Partial| parts.push(p.to_s())));
        assert_eq!(full.text(), STOCK_CONTENT);
        assert_eq!(parts.len(), CHUNK_COUNT);
        assert!(parts.iter().all(|p| !p.is_empty()));
        assert_eq!(parts.concat(), STOCK_CONTENT);
    }

    #[test]
    fn answers_at_once_without_a_block() {
        assert_eq!(perform_completion(None).text(), STOCK_CONTENT);
    }
}
