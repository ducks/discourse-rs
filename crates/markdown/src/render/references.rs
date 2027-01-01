//! engine.js's `setupLimitReferenceExpansion`: how much urls and titles
//! link references (`[label]: url "title"`) may add to a post. The first
//! use of a label always renders; a repeat that would pass the limit finds
//! no reference and stays text.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use markdown_it::common::utils::{escape_html, normalize_reference};
use markdown_it::generics::inline::full_link::{LinkPrefixScanner, LinkScanner};
use markdown_it::parser::block::{BlockRule, BlockState};
use markdown_it::parser::inline::{InlineRule, InlineState};
use markdown_it::plugins::cmark::block::reference::{
    CustomReferenceMap, DefaultReferenceMap, ReferenceMap,
};
use markdown_it::{MarkdownIt, Node};

/// `REFERENCE_EXPANSION_BUDGET_CHARS`
const BUDGET_CHARS: usize = 100_000;

/// What is being parsed: a lookup costs nothing while rules only scan
/// ahead, nor inside an image's alt, which renders as plain text.
#[derive(Debug, Default, Clone, Copy)]
struct Place {
    silent: bool,
    in_image: bool,
    in_alt: bool,
}

#[derive(Debug, Default)]
struct Budget {
    remaining: usize,
    seen: HashSet<String>,
    costs: HashMap<String, usize>,
    place: Place,
}

#[derive(Debug)]
struct BoundedReferences {
    map: DefaultReferenceMap,
    budget: Mutex<Budget>,
}

impl BoundedReferences {
    fn budget(&self) -> MutexGuard<'_, Budget> {
        self.budget.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn js_length(s: &str) -> usize {
    s.encode_utf16().count()
}

impl CustomReferenceMap for BoundedReferences {
    fn insert(&mut self, label: String, destination: String, title: Option<String>) -> bool {
        self.map.insert(label, destination, title)
    }

    fn get(&self, label: &str) -> Option<(&str, Option<&str>)> {
        let found = self.map.get(label)?;
        let mut budget = self.budget();
        if budget.place.in_alt {
            return Some(found);
        }
        let key = normalize_reference(label);
        let cost = *budget.costs.entry(key.clone()).or_insert_with(|| {
            js_length(&escape_html(found.0)) + found.1.map_or(0, |t| js_length(&escape_html(t)))
        });
        if budget.seen.contains(&key) && cost > budget.remaining {
            return None;
        }
        if !budget.place.silent {
            budget.seen.insert(key);
            budget.remaining = budget.remaining.saturating_sub(cost);
        }
        Some(found)
    }
}

/// Puts the limited map in place before the first reference is read.
struct LimitReferences;
impl BlockRule for LimitReferences {
    fn check(_: &mut BlockState) -> Option<()> {
        None
    }

    fn run(state: &mut BlockState) -> Option<(Node, usize)> {
        if !state.root_ext.contains::<ReferenceMap>() {
            let remaining = js_length(state.src).max(BUDGET_CHARS);
            state.root_ext.insert(ReferenceMap::new(BoundedReferences {
                map: DefaultReferenceMap::new(),
                budget: Mutex::new(Budget {
                    remaining,
                    ..Budget::default()
                }),
            }));
        }
        None
    }
}

fn set_place(state: &InlineState, change: impl FnOnce(Place) -> Place) -> Place {
    let Some(references) = state
        .root_ext
        .get::<ReferenceMap>()
        .and_then(|m| m.downcast_ref::<BoundedReferences>())
    else {
        return Place::default();
    };
    let mut budget = references.budget();
    let old = budget.place;
    budget.place = change(old);
    old
}

fn within<T>(
    state: &mut InlineState,
    change: impl FnOnce(Place) -> Place,
    parse: impl FnOnce(&mut InlineState) -> T,
) -> T {
    let old = set_place(state, change);
    let out = parse(state);
    set_place(state, |_| old);
    out
}

/// Inline content parsed apart from what surrounds it (an inline note): an
/// image's alt around it doesn't make its links plain text.
pub(super) fn apart<T>(state: &mut InlineState, parse: impl FnOnce(&mut InlineState) -> T) -> T {
    within(
        state,
        |place| Place {
            in_image: false,
            in_alt: false,
            ..place
        },
        parse,
    )
}

fn silent(place: Place) -> Place {
    Place {
        silent: true,
        ..place
    }
}

/// A link or an image met while an image is parsed is in its alt.
fn entering(image: bool) -> impl FnOnce(Place) -> Place {
    move |place| Place {
        silent: place.silent,
        in_alt: place.in_alt || place.in_image,
        in_image: image,
    }
}

type LinkRule = LinkScanner<false>;
type ImageRule = LinkPrefixScanner<'!', true>;

struct LimitedLink;
impl InlineRule for LimitedLink {
    const MARKER: char = '[';

    fn check(state: &mut InlineState) -> Option<usize> {
        within(state, silent, LinkRule::check)
    }

    fn run(state: &mut InlineState) -> Option<(Node, usize)> {
        within(state, entering(false), LinkRule::run)
    }
}

struct LimitedImage;
impl InlineRule for LimitedImage {
    const MARKER: char = '!';

    fn check(state: &mut InlineState) -> Option<usize> {
        within(state, silent, ImageRule::check)
    }

    fn run(state: &mut InlineState) -> Option<(Node, usize)> {
        within(state, entering(true), ImageRule::run)
    }
}

/// Right after the CommonMark rules, whose link and image rules these take
/// the place of: the features' own `[` rules come later.
pub fn add(md: &mut MarkdownIt) {
    md.block.add_rule::<LimitReferences>().before_all();
    md.inline.remove_rule::<LinkRule>();
    md.inline.remove_rule::<ImageRule>();
    md.inline.add_rule::<LimitedLink>();
    md.inline.add_rule::<LimitedImage>();
}
