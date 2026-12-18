//! An interception rule: which value (a JSON path in a column, a query parameter of `uri`, or a
//! fixed field such as `ip`) and what happens to it before the row is stored.
//!
//! The server applies a workspace's rules to the rows it receives, and the agents apply the same
//! rules to the rows they are about to send: both run this module. `contract/rules.json` holds the
//! cases every implementation (this one, the PHP agent, the Go agent) must give the same result
//! on.

mod apply;
mod text;

use serde::{Deserialize, Serialize};

pub use apply::{HashPolicy, json_columns};
#[cfg(feature = "keyed-hash")]
pub use text::keyed_hash;
pub use text::{
    decoded, encoded, ends, is_email, is_hashed_text, is_hidden_text, partial, rewrite_query,
    truncate_ip,
};

use crate::LogRecord;

/// Where a rule looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Every JSON column below.
    Json,
    Context,
    Extra,
    RequestInput,
    JobProps,
    Measures,
    Breadcrumbs,
    /// A query parameter of `uri` (`path` names it, `*` for all).
    Uri,
    Ip,
    UserId,
    UserAgent,
}

impl Target {
    pub const ALL: [Self; 11] = [
        Self::Json,
        Self::Context,
        Self::Extra,
        Self::RequestInput,
        Self::JobProps,
        Self::Measures,
        Self::Breadcrumbs,
        Self::Uri,
        Self::Ip,
        Self::UserId,
        Self::UserAgent,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|target| target.as_str() == value)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Context => "context",
            Self::Extra => "extra",
            Self::RequestInput => "request_input",
            Self::JobProps => "job_props",
            Self::Measures => "measures",
            Self::Breadcrumbs => "breadcrumbs",
            Self::Uri => "uri",
            Self::Ip => "ip",
            Self::UserId => "user_id",
            Self::UserAgent => "user_agent",
        }
    }

    /// Whether a rule on `self` can reach a value a rule on `other` reaches: the same target, or
    /// `json` and any one JSON column.
    pub fn overlaps(self, other: Self) -> bool {
        let json_column = |target: Self| {
            matches!(
                target,
                Self::Context
                    | Self::Extra
                    | Self::RequestInput
                    | Self::JobProps
                    | Self::Measures
                    | Self::Breadcrumbs
            )
        };

        self == other
            || (self == Self::Json && json_column(other))
            || (other == Self::Json && json_column(self))
    }

    /// A JSON path (or, for `uri`, a parameter name) is required.
    pub fn needs_path(self) -> bool {
        !matches!(self, Self::Ip | Self::UserId | Self::UserAgent)
    }
}

/// What a matching value becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Not stored at all.
    Drop,
    /// Replaced by `********`.
    Mask,
    /// Replaced by a keyed hash (`h:` and 32 hex): the same value always gives the same hash in
    /// the workspace, so a person can still be followed without being named.
    Hash,
    /// Partly kept: the domain of an email, the network of an IP, the ends of other text.
    Partial,
}

impl Action {
    pub const ALL: [Self; 4] = [Self::Drop, Self::Mask, Self::Hash, Self::Partial];

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| action.as_str() == value)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drop => "drop",
            Self::Mask => "mask",
            Self::Hash => "hash",
            Self::Partial => "partial",
        }
    }
}

/// One step of a path: a key (compared without case), `*` (any key) or `**` (any depth).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Key(String),
    Any,
    Deep,
}

/// The longest path a rule may hold, in characters.
pub const MAX_PATH_LEN: usize = 255;

/// `user.email`, `*.email`, `**.password`, `items.*.iban`: keys separated by dots, arrays
/// crossed without a step. A path cannot end with `**`.
pub fn parse_path(path: &str) -> Result<Vec<Segment>, &'static str> {
    let path = path.trim();
    if path.is_empty() {
        return Err("Give a path, such as user.email or **.email.");
    }
    if path.chars().count() > MAX_PATH_LEN {
        return Err("This path is too long.");
    }
    let segments: Vec<Segment> = path
        .split('.')
        .map(|part| match part.trim() {
            "*" => Ok(Segment::Any),
            "**" => Ok(Segment::Deep),
            "" => Err("A path cannot hold an empty key (two dots in a row)."),
            key if key.contains('*') => Err("Use * or ** alone between dots."),
            key => Ok(Segment::Key(key.to_lowercase())),
        })
        .collect::<Result<_, _>>()?;
    if segments.last() == Some(&Segment::Deep) {
        return Err("A path cannot end with **: name the key, as in **.email.");
    }
    // Each `**` multiplies the walk by the depth of the document: one keeps it linear.
    if segments
        .iter()
        .filter(|segment| **segment == Segment::Deep)
        .count()
        > 1
    {
        return Err("Use ** only once in a path.");
    }

    Ok(segments)
}

/// A rule ready to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub target: Target,
    pub path: Vec<Segment>,
    pub action: Action,
}

impl Rule {
    /// `None` for a stored rule that no longer parses (it is skipped, never fatal).
    pub fn compile(target: &str, path: Option<&str>, action: &str) -> Option<Self> {
        let target = Target::parse(target)?;
        let action = Action::parse(action)?;
        let path = if target.needs_path() {
            parse_path(path?).ok()?
        } else {
            Vec::new()
        };

        Some(Self {
            target,
            path,
            action,
        })
    }

    /// The rule as it is stored and sent: `path` is written back as keys separated by dots.
    pub fn to_wire(&self) -> WireRule {
        let path = self.target.needs_path().then(|| {
            self.path
                .iter()
                .map(|segment| match segment {
                    Segment::Key(key) => key.as_str(),
                    Segment::Any => "*",
                    Segment::Deep => "**",
                })
                .collect::<Vec<_>>()
                .join(".")
        });

        WireRule {
            target: self.target.as_str().to_owned(),
            path,
            action: self.action.as_str().to_owned(),
        }
    }

    /// For `uri`: whether a query parameter is the one the rule names.
    pub fn names_parameter(&self, name: &str) -> bool {
        match self.path.as_slice() {
            [Segment::Any] => true,
            [Segment::Key(key)] => same_key(name, key),
            _ => false,
        }
    }
}

/// A rule as the server sends it to the agents (`GET /api/owlogs/rules`) and stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRule {
    pub target: String,
    #[serde(default)]
    pub path: Option<String>,
    pub action: String,
}

/// The rules of a workspace, ready to apply to rows.
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    rules: Vec<Rule>,
    hash: HashPolicy,
}

impl RuleSet {
    /// `Hash` rules are kept only when `hash` can hash (a key) or must mask: with
    /// [`HashPolicy::Skip`] they are left out, as an agent does (it never holds the key, and
    /// masking would destroy the value before the server can pseudonymise it).
    pub fn new(rules: Vec<Rule>, hash: HashPolicy) -> Self {
        let rules = match hash {
            HashPolicy::Skip => rules
                .into_iter()
                .filter(|rule| rule.action != Action::Hash)
                .collect(),
            _ => rules,
        };
        Self { rules, hash }
    }

    /// Compiles rules received as text; the ones that do not parse are skipped and counted.
    pub fn from_wire(wire: &[WireRule], hash: HashPolicy) -> (Self, usize) {
        let rules: Vec<Rule> = wire
            .iter()
            .filter_map(|rule| Rule::compile(&rule.target, rule.path.as_deref(), &rule.action))
            .collect();
        let skipped = wire.len() - rules.len();

        (Self::new(rules, hash), skipped)
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn hash_policy(&self) -> &HashPolicy {
        &self.hash
    }

    /// Applies every rule, in order, to `row`.
    pub fn apply(&self, row: &mut LogRecord) {
        for rule in &self.rules {
            self.apply_rule(rule, row);
        }
    }
}

/// Whether a key of the document is `key` (already lowercase), without allocating for ASCII.
pub fn same_key(name: &str, key: &str) -> bool {
    if name.is_ascii() {
        name.eq_ignore_ascii_case(key)
    } else {
        name.to_lowercase() == key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_read_as_keys_and_wildcards() {
        assert_eq!(
            parse_path("User.*.Email"),
            Ok(vec![
                Segment::Key("user".to_owned()),
                Segment::Any,
                Segment::Key("email".to_owned())
            ])
        );
        assert_eq!(
            parse_path("**.iban"),
            Ok(vec![Segment::Deep, Segment::Key("iban".to_owned())])
        );
        assert!(parse_path("user..email").is_err());
        assert!(parse_path("user.**").is_err());
        assert!(parse_path("user.em*il").is_err());
        assert!(parse_path(" ").is_err());
    }

    #[test]
    fn a_rule_is_written_back_as_it_was_read() {
        for (target, path, action) in [
            ("context", Some("User.*.Email"), "mask"),
            ("json", Some("**.iban"), "partial"),
            ("uri", Some("*"), "drop"),
            ("ip", None, "partial"),
        ] {
            let wire = Rule::compile(target, path, action)
                .expect("a rule")
                .to_wire();

            assert_eq!(wire.path.as_deref(), path.map(str::to_lowercase).as_deref());
            assert_eq!(
                (wire.target.as_str(), wire.action.as_str()),
                (target, action)
            );
        }
    }

    #[test]
    fn a_path_holds_at_most_one_deep_wildcard() {
        assert!(parse_path("**.**.email").is_err());
        assert!(parse_path("**.user.**.email").is_err());
        assert!(parse_path("user.**.email").is_ok());
    }

    #[test]
    fn a_stored_rule_that_no_longer_parses_is_skipped() {
        assert!(Rule::compile("context", Some("user.email"), "hash").is_some());
        assert!(Rule::compile("ip", None, "partial").is_some());
        assert!(Rule::compile("context", None, "mask").is_none());
        assert!(Rule::compile("nowhere", Some("a"), "mask").is_none());
        assert!(Rule::compile("context", Some("a"), "explode").is_none());
    }
}
