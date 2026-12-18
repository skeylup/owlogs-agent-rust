//! Applies a [`RuleSet`] to a row.

use serde_json::{Map, Value};

use super::text::{decoded, encoded, is_hidden_text, partial, rewrite_query, text_of, truncate_ip};
use super::{Action, Rule, RuleSet, Segment, Target, same_key};
use crate::LogRecord;
use crate::redaction::MASK;

/// What the `hash` action does.
#[derive(Debug, Clone, Default)]
pub enum HashPolicy {
    /// The rule is left out: an agent never holds the key, and masking would destroy the value
    /// before the server can pseudonymise it.
    #[default]
    Skip,
    /// The value is masked (a workspace whose key cannot be read).
    Mask,
    /// A keyed hash (`h:` and 32 hex characters): the same value always gives the same hash.
    #[cfg(feature = "keyed-hash")]
    Key(Vec<u8>),
}

impl RuleSet {
    pub(super) fn apply_rule(&self, rule: &Rule, row: &mut LogRecord) {
        let change = Change {
            set: self,
            action: rule.action,
        };
        match rule.target {
            Target::Json => {
                for value in json_columns(row).into_iter().flatten() {
                    apply_path(value, &rule.path, &change);
                }
            }
            Target::Context => apply_column(&mut row.context, &rule.path, &change),
            Target::Extra => apply_column(&mut row.extra, &rule.path, &change),
            Target::RequestInput => apply_column(&mut row.request_input, &rule.path, &change),
            Target::JobProps => apply_column(&mut row.job_props, &rule.path, &change),
            Target::Measures => apply_column(&mut row.measures, &rule.path, &change),
            Target::Breadcrumbs => apply_column(&mut row.breadcrumbs, &rule.path, &change),
            Target::Uri => {
                // The value is read as the application reads it, so `ada%40x.io` hashes as
                // `ada@x.io` does in a JSON column.
                if let Some(uri) = &mut row.uri
                    && let Some(changed) = rewrite_query(uri, |name, value| {
                        rule.names_parameter(name).then(|| {
                            change
                                .value(&Value::String(decoded(value).into_owned()))
                                .map(|new| encoded(&text_of(&new)))
                        })
                    })
                {
                    *uri = changed;
                }
            }
            Target::Ip => {
                row.ip = row.ip.take().and_then(|ip| match rule.action {
                    Action::Partial if !is_hidden_text(&ip) => Some(truncate_ip(&ip)),
                    _ => change
                        .value(&Value::String(ip))
                        .map(|value| text_of(&value)),
                });
            }
            Target::UserId => {
                // `extra.user.id` is where agents send it when their middleware ran too early:
                // it is the same identifier, hidden the same way (a missing `user_id` is filled
                // from it after the rules).
                row.user_id = row.user_id.take().and_then(|id| change.value(&id));
                if let Some(Value::Object(extra)) = &mut row.extra
                    && let Some(Value::Object(user)) = extra.get_mut("user")
                {
                    change.apply_to_entries(user, |name| same_key(name, "id"));
                }
            }
            Target::UserAgent => {
                row.user_agent = row.user_agent.take().and_then(|agent| {
                    change
                        .value(&Value::String(agent))
                        .map(|value| text_of(&value))
                });
            }
        }
    }

    /// The new value, `None` to drop it. A value already hidden (hashed or masked) by another
    /// rule is kept as it is, so overlapping rules never hash a hash.
    fn transform(&self, action: Action, value: &Value) -> Option<Value> {
        match action {
            Action::Drop => None,
            Action::Mask => Some(Value::from(MASK)),
            Action::Hash | Action::Partial if is_hidden(value) => Some(value.clone()),
            Action::Hash => Some(Value::String(self.hashed(value))),
            Action::Partial => Some(Value::String(partial(value))),
        }
    }

    fn hashed(&self, value: &Value) -> String {
        match &self.hash {
            #[cfg(feature = "keyed-hash")]
            HashPolicy::Key(key) => super::text::keyed_hash(key, value),
            _ => {
                let _ = value;
                MASK.to_owned()
            }
        }
    }
}

/// Already hashed or masked.
fn is_hidden(value: &Value) -> bool {
    value.as_str().is_some_and(is_hidden_text)
}

/// One rule's action, ready to run on the values its path reaches.
struct Change<'a> {
    set: &'a RuleSet,
    action: Action,
}

impl Change<'_> {
    fn value(&self, value: &Value) -> Option<Value> {
        self.set.transform(self.action, value)
    }

    /// Changes (or removes) the entries of `map` that `matches` names, keeping the order.
    fn apply_to_entries(&self, map: &mut Map<String, Value>, matches: impl Fn(&str) -> bool) {
        if self.action == Action::Drop {
            // `retain` keeps the order of the other keys (`remove` would swap the last one in).
            map.retain(|name, _| !matches(name));
            return;
        }
        for (name, item) in map.iter_mut() {
            if matches(name)
                && let Some(new) = self.value(item)
            {
                *item = new;
            }
        }
    }
}

/// The JSON columns of a row.
pub fn json_columns(row: &mut LogRecord) -> [&mut Option<Value>; 6] {
    [
        &mut row.context,
        &mut row.extra,
        &mut row.request_input,
        &mut row.job_props,
        &mut row.measures,
        &mut row.breadcrumbs,
    ]
}

fn apply_column(column: &mut Option<Value>, path: &[Segment], change: &Change<'_>) {
    if let Some(value) = column {
        apply_path(value, path, change);
    }
}

/// Walks `path` from `value`; arrays are crossed without a step, and a last `*` reaches the
/// plain values of an array too (`emails.*` on `["a@x.io", "b@y.io"]`).
fn apply_path(value: &mut Value, path: &[Segment], change: &Change<'_>) {
    let Some((first, rest)) = path.split_first() else {
        return;
    };
    if let Value::Array(items) = value {
        if *first == Segment::Any && rest.is_empty() {
            apply_to_items(items, path, change);
        } else {
            items
                .iter_mut()
                .for_each(|item| apply_path(item, path, change));
        }
        return;
    }
    if *first == Segment::Deep {
        // `**` is zero or more levels: the rest here, and the whole path in every child. A path
        // holds one `**` at most, so each value is reached once.
        apply_path(value, rest, change);
        if let Value::Object(map) = value {
            map.values_mut()
                .for_each(|child| apply_path(child, path, change));
        }
        return;
    }
    let Value::Object(map) = value else {
        return;
    };
    let matches = |name: &str| match first {
        Segment::Key(key) => same_key(name, key),
        _ => true,
    };
    if rest.is_empty() {
        change.apply_to_entries(map, matches);
        return;
    }
    for (name, child) in map.iter_mut() {
        if matches(name) {
            apply_path(child, rest, change);
        }
    }
}

/// A last `*` on an array: its plain values change, its objects and arrays are crossed.
fn apply_to_items(items: &mut Vec<Value>, path: &[Segment], change: &Change<'_>) {
    let is_container = |item: &Value| item.is_object() || item.is_array();
    if change.action == Action::Drop {
        items.retain(is_container);
    }
    for item in items.iter_mut() {
        if is_container(item) {
            apply_path(item, path, change);
        } else if let Some(new) = change.value(item) {
            *item = new;
        }
    }
}
