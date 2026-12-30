//! Tools::Time and Tools::RandomPicker.

use rand::Rng;
use rand::seq::SliceRandom;
use serde_json::{Value, json};

use super::details;
use crate::plugins::ai::agents::bot::{Found, Invocation};
use crate::plugins::ai::completions::Cx;

/// The time where it is asked for, the server's when there is no such zone.
pub(super) fn time(cx: &Cx<'_>, call: &Invocation) -> Found {
    let timezone = call.parameters.get("timezone").and_then(Value::as_str);
    let timezone = timezone.unwrap_or_default();
    let now = crate::clock::now();
    let time = match crate::plugins::cakeday::zone(timezone) {
        Some(zone) => {
            let there = now.with_timezone(&zone);
            // TimeWithZone#to_s names UTC, and gives others' offset.
            let utc = there.format("%Z").to_string() == "UTC";
            let format = if utc {
                "%Y-%m-%d %H:%M:%S UTC"
            } else {
                "%Y-%m-%d %H:%M:%S %z"
            };
            there.format(format).to_string()
        }
        None => now.format("%Y-%m-%d %H:%M:%S %z").to_string(),
    };
    Found {
        details: details(cx, call, &[("timezone", timezone), ("time", &time)]),
        result: json!({ "args": { "timezone": timezone }, "time": time }),
        ..Found::default()
    }
}

/// One of the options; or, when any is a range or a list, one from each.
pub(super) fn random_picker(cx: &Cx<'_>, call: &Invocation) -> Found {
    let options = match call.parameters.get("options") {
        Some(Value::Array(options)) => options.clone(),
        Some(other) => vec![other.clone()],
        None => Vec::new(),
    };
    let texts: Vec<String> = options
        .iter()
        .map(|o| match o {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect();
    let mut rng = rand::thread_rng();
    let result = if texts.iter().all(|o| range(o).is_none() && !o.contains(',')) {
        json!(texts.choose(&mut rng))
    } else {
        texts
            .iter()
            .map(|option| match range(option) {
                Some((low, high)) if low <= high => json!(rng.gen_range(low..=high)),
                // `rand(6..1)` is nil.
                Some(_) => Value::Null,
                None if option.contains(',') => {
                    let list = crate::ruby::split(option, ",");
                    json!(
                        list.choose(&mut rng)
                            .map(|picked| crate::ruby::strip(picked))
                    )
                }
                None => json!(format!("Invalid format: {option}")),
            })
            .collect()
    };
    let picked = match &result {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => crate::ruby::inspect_json(other),
    };
    let offered = crate::ruby::inspect_json(&json!(options));
    Found {
        details: details(cx, call, &[("options", &offered), ("result", &picked)]),
        result: json!({ "options": options, "result": result }),
        ..Found::default()
    }
}

/// `1-6`
fn range(option: &str) -> Option<(i64, i64)> {
    let (low, high) = option.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(low) && digits(high)).then(|| (crate::ruby::to_i(low), crate::ruby::to_i(high)))
}

#[cfg(test)]
mod tests {
    use super::range;

    #[test]
    fn ranges_are_two_numbers() {
        assert_eq!(range("1-6"), Some((1, 6)));
        for other in ["1-", "-6", "1-6-9", "a-b", "1 - 6", "16"] {
            assert_eq!(range(other), None, "{other}");
        }
    }
}
