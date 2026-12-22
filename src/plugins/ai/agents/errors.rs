//! ActiveModel's errors for the agent and tool models: messages looked up
//! as ActiveModel looks them up (the model's own attribute keys, then the
//! shared ones), and full messages with the attribute's human name.

use serde_json::Value;

use crate::i18n::I18n;
use crate::plugins::ai::llm_model::{is_integer, parse_number};

pub struct Errors<'a> {
    i18n: &'a I18n,
    /// The model's i18n key (`ai_tool`, `ai_agent`, ...).
    model: &'static str,
    pub messages: Vec<String>,
    /// The attribute of each message, for `errors[attr].any?`.
    pub attrs: Vec<String>,
}

impl<'a> Errors<'a> {
    pub fn new(i18n: &'a I18n, model: &'static str) -> Self {
        Errors {
            i18n,
            model,
            messages: Vec::new(),
            attrs: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn any_on(&self, attr: &str) -> bool {
        self.attrs.iter().any(|a| a == attr)
    }

    /// The message for `key` on `attr`: the model's attribute key, the
    /// model's key, then activerecord's and the shared `errors.messages`.
    fn lookup(&self, attr: &str, key: &str, count: Option<i64>, args: &[(&str, &str)]) -> String {
        let candidates = [
            format!(
                "activerecord.errors.models.{}.attributes.{attr}.{key}",
                self.model
            ),
            format!("activerecord.errors.models.{}.{key}", self.model),
            format!("activerecord.errors.messages.{key}"),
            format!("errors.attributes.{attr}.{key}"),
            format!("errors.messages.{key}"),
        ];
        for candidate in &candidates {
            // A count message is pluralized (too_long) or takes the count
            // as an argument (greater_than).
            let found = match count {
                Some(n) => self.i18n.t_count(candidate, n, args).or_else(|| {
                    let n = n.to_string();
                    let mut with: Vec<(&str, &str)> = args.to_vec();
                    with.push(("count", &n));
                    self.i18n.t_with(candidate, &with)
                }),
                None => self.i18n.t_with(candidate, args),
            };
            if let Some(m) = found {
                return m;
            }
        }
        format!("Translation missing: en.{}", candidates[4])
    }

    /// `errors.add(attr, key, **args)`
    pub fn add(&mut self, attr: &str, key: &str, args: &[(&str, &str)]) {
        let message = self.lookup(attr, key, None, args);
        self.add_message(attr, &message);
    }

    /// `errors.add(attr, key, count:)`
    pub fn add_count(&mut self, attr: &str, key: &str, count: i64) {
        let message = self.lookup(attr, key, Some(count), &[]);
        self.add_message(attr, &message);
    }

    /// `errors.add(attr, message)` with a message of its own (`:base` has
    /// no attribute name).
    pub fn add_message(&mut self, attr: &str, message: &str) {
        self.attrs.push(attr.to_string());
        if attr == "base" {
            self.messages.push(message.to_string());
        } else {
            let human = self.human_attribute_name(attr);
            self.messages.push(format!("{human} {message}"));
        }
    }

    /// `human_attribute_name`: the model's names, else the attribute
    /// humanized.
    pub fn human_attribute_name(&self, attr: &str) -> String {
        if let Some(name) = self
            .i18n
            .t(&format!("activerecord.attributes.{}.{attr}", self.model))
        {
            return name.to_string();
        }
        humanize(attr)
    }

    /// `validates attr, presence: true` of a string.
    pub fn presence(&mut self, attr: &str, value: Option<&str>) -> bool {
        if value.is_none_or(crate::ruby::is_blank) {
            self.add(attr, "blank", &[]);
            return false;
        }
        true
    }

    /// `validates attr, length: { maximum: }` (in characters).
    pub fn max_length(&mut self, attr: &str, value: Option<&str>, max: i64) {
        if value.is_some_and(|v| v.chars().count() as i64 > max) {
            self.add_count(attr, "too_long", max);
        }
    }

    /// `validates attr, numericality: { ... }` over the value as given
    /// (`allow_nil` skips a nil cast value).
    pub fn numericality(&mut self, attr: &str, raw: &Value, cast_nil: bool, rules: &Numericality) {
        if rules.allow_nil && cast_nil {
            return;
        }
        let Some(number) = parse_number(raw) else {
            self.add(attr, "not_a_number", &[]);
            return;
        };
        if rules.only_integer && !is_integer(raw) {
            self.add(attr, "not_an_integer", &[]);
            return;
        }
        type Check = (&'static str, Option<f64>, fn(f64, f64) -> bool);
        let checks: [Check; 3] = [
            ("greater_than", rules.greater_than, |n, l| n > l),
            (
                "greater_than_or_equal_to",
                rules.greater_than_or_equal_to,
                |n, l| n >= l,
            ),
            (
                "less_than_or_equal_to",
                rules.less_than_or_equal_to,
                |n, l| n <= l,
            ),
        ];
        for (key, limit, ok) in checks {
            if let Some(limit) = limit
                && !ok(number, limit)
            {
                self.add_count(attr, key, limit as i64);
            }
        }
    }
}

/// A numericality validation's options. The models also pass `maximum:`,
/// which NumericalityValidator does not know and ignores, so it is not
/// here.
#[derive(Default)]
pub struct Numericality {
    pub greater_than: Option<f64>,
    pub greater_than_or_equal_to: Option<f64>,
    pub less_than_or_equal_to: Option<f64>,
    pub only_integer: bool,
    pub allow_nil: bool,
}

/// `ActiveSupport::Inflector.humanize` of an attribute: `_id` dropped,
/// underscores as spaces, the first letter capitalized.
pub fn humanize(attr: &str) -> String {
    let base = attr.strip_suffix("_id").unwrap_or(attr).replace('_', " ");
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}
