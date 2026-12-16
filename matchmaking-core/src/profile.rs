use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Where a value came from. AI-inferred values must never silently overwrite
/// user/matchmaker-provided ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    User,
    Matchmaker,
    Questionnaire,
    AiInferred,
    /// Found by the local rule extractor: never applied automatically, and never outranks a person.
    RuleExtracted,
}

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Bool(_) => "bool",
            Value::Num(_) => "number",
            Value::Text(_) => "text",
            Value::List(_) => "list",
            Value::Records(_) => "records",
        }
    }
}

impl Provenance {
    /// Higher rank wins when two sources disagree.
    pub fn rank(self) -> u8 {
        match self {
            Provenance::AiInferred | Provenance::RuleExtracted => 0,
            Provenance::Questionnaire => 1,
            Provenance::User => 2,
            Provenance::Matchmaker => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Bool(bool),
    Num(f64),
    Text(String),
    List(Vec<String>),
    /// Repeating sub-records, e.g. one entry per child. (An empty JSON array reads back as an empty
    /// `List`; validation accepts that as "no records".)
    Records(Vec<BTreeMap<String, Value>>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub value: Value,
    pub source: Provenance,
    /// The text exactly as the candidate typed it (or the label of the button they tapped). `None` when the
    /// value was written by a matchmaker or the app, so a plain `set` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

/// A profile is a bag of registry-defined fields, not a fixed table row.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub fields: BTreeMap<String, Entry>,
}

impl Profile {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into(), fields: BTreeMap::new() }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields.get(key).map(|e| &e.value)
    }

    /// Set a field. An AI-inferred value is refused if a higher-trust value exists.
    /// Returns true if the value was stored.
    pub fn set(&mut self, key: &str, value: Value, source: Provenance) -> bool {
        if let Some(existing) = self.fields.get(key) {
            if source.rank() < existing.source.rank() {
                return false;
            }
        }
        self.fields.insert(key.to_string(), Entry { value, source, raw: None });
        true
    }

    /// Set a field while remembering the exact text the candidate typed. A blank raw string is treated as absent.
    pub fn set_with_raw(&mut self, key: &str, value: Value, source: Provenance, raw: Option<String>) -> bool {
        if let Some(existing) = self.fields.get(key) {
            if source.rank() < existing.source.rank() {
                return false;
            }
        }
        let raw = raw.map(|r| r.trim().to_string()).filter(|r| !r.is_empty());
        self.fields.insert(key.to_string(), Entry { value, source, raw });
        true
    }

    /// The exact text the candidate typed for a field, when it was recorded.
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(|e| e.raw.as_deref()).filter(|r| !r.trim().is_empty())
    }

    /// Drop a field. Only for undoing an agent's own write; a person's edit goes through `set`.
    pub fn remove(&mut self, key: &str) -> Option<Entry> {
        self.fields.remove(key)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ValidationIssue {
    pub field: String,
    pub message: String,
}

impl Profile {
    /// Report every stored value that does not fit its registered field.
    pub fn validate(&self, registry: &crate::field::FieldRegistry) -> Vec<ValidationIssue> {
        self.fields
            .iter()
            .filter_map(|(k, e)| {
                registry.validate_value(k, &e.value).err().map(|message| ValidationIssue { field: k.clone(), message })
            })
            .collect()
    }

    /// Fraction (0..=1) of `required` fields that have a value; None if no field is required.
    /// Compatibility shim: delegates to [`Profile::completion_report`].
    pub fn completeness(&self, registry: &crate::field::FieldRegistry) -> Option<f64> {
        self.completion_report(registry, &CompletionContext::default()).completeness
    }

    /// Required fields that are still empty: the "missing information" list.
    /// Compatibility shim: delegates to [`Profile::completion_report`].
    pub fn missing_required(&self, registry: &crate::field::FieldRegistry) -> Vec<String> {
        let mut out = vec![];
        for issue in self.completion_report(registry, &CompletionContext::default()).issues {
            if matches!(issue.kind, CompletionIssueKind::Missing | CompletionIssueKind::Blank) && !out.contains(&issue.field) {
                out.push(issue.field);
            }
        }
        out
    }
}

/// Inputs that are not stored on the profile itself. `big5_applies` is true when a
/// questionnaire assigned to this person targets a Big Five field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionContext {
    pub big5_applies: bool,
    /// How many usable photos the profile has. Every profile needs at least one.
    #[serde(default)]
    pub photo_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionIssueKind {
    Missing,
    Blank,
    Invalid,
    IncompleteRecord,
    CountMismatch,
    Contradiction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionIssue {
    pub field: String,
    pub kind: CompletionIssueKind,
    pub detail: Option<String>,
}

impl CompletionIssue {
    fn new(field: &str, kind: CompletionIssueKind, detail: Option<String>) -> Self {
        Self { field: field.to_string(), kind, detail }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionReport {
    /// Number of required top-level fields that apply (a records group counts as one).
    pub applicable: usize,
    /// How many of those are present and valid.
    pub filled: usize,
    /// `filled / applicable`, or `None` when no field applies.
    pub completeness: Option<f64>,
    pub issues: Vec<CompletionIssue>,
}

impl CompletionReport {
    pub fn is_complete(&self) -> bool {
        self.issues.is_empty() && self.completeness.map_or(true, |c| c >= 1.0)
    }
}

/// A value that is present and passes the semantic checks for its field.
enum FieldCheck {
    Filled,
    Issue(CompletionIssueKind, Option<String>),
}

fn is_big5(key: &str) -> bool {
    key.starts_with("big5_")
}

fn digits_count(s: &str) -> usize {
    s.chars().filter(|c| c.is_ascii_digit()).count()
}

fn valid_phone(s: &str) -> bool {
    let allowed = |c: char| c.is_ascii_digit() || matches!(c, '+' | '-' | ' ' | '(' | ')' | '.' | '\u{2013}' | '\u{2014}');
    if !s.chars().all(allowed) {
        return false;
    }
    let n = digits_count(s);
    (7..=15).contains(&n)
}

fn valid_telegram_username(s: &str) -> bool {
    let s = s.trim();
    let body = s.strip_prefix('@').unwrap_or(s);
    let len = body.chars().count();
    (5..=32).contains(&len) && body.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A real calendar date in `YYYY-MM-DD` form, with the age it implies.
fn parse_dob(s: &str) -> Option<(i32, u32, u32)> {
    let s = s.trim();
    let mut parts = s.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || s.len() != 10 {
        return None;
    }
    if !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if d > days {
        return None;
    }
    Some((y, m, d))
}

fn age_from_dob(dob: &str, today: (i32, u32, u32)) -> Option<i32> {
    let (y, m, d) = parse_dob(dob)?;
    let (ty, tm, td) = today;
    if (y, m, d) > (ty, tm, td) {
        return None;
    }
    let mut age = ty - y;
    if (m, d) > (tm, td) {
        age -= 1;
    }
    Some(age)
}

/// The age a stored ISO birth date implies today, or `None` if the date is not a real past date.
pub fn age_from_date(dob: &str) -> Option<i32> {
    age_from_dob(dob, today())
}

fn today() -> (i32, u32, u32) {
    // No chrono dependency in this crate; use the system clock via std.
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs / 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn is_integer(n: f64) -> bool {
    n.is_finite() && n.fract() == 0.0
}

/// Check a proposed top-level scalar using the same rules as profile completion.
pub fn field_issue(registry: &crate::field::FieldRegistry, key: &str, value: &Value) -> Option<CompletionIssueKind> {
    let Some(def) = registry.get(key) else { return Some(CompletionIssueKind::Invalid) };
    match check_scalar(key, def, value, false) {
        FieldCheck::Filled => None,
        FieldCheck::Issue(kind, _) => Some(kind),
    }
}

fn check_scalar(key: &str, def: &crate::field::FieldDef, v: &Value, is_child: bool) -> FieldCheck {
    use crate::field::FieldKind;
    // Type/shape first: anything that does not fit the kind is Invalid.
    if let Err(_) = def.kind.validate(v) {
        return FieldCheck::Issue(CompletionIssueKind::Invalid, None);
    }
    match (&def.kind, v) {
        (FieldKind::Text, Value::Text(t)) => {
            let t = t.trim();
            if t.is_empty() {
                return FieldCheck::Issue(CompletionIssueKind::Blank, None);
            }
            match key {
                "phone" if !valid_phone(t) => FieldCheck::Issue(CompletionIssueKind::Invalid, None),
                "telegram_username" if !valid_telegram_username(t) => FieldCheck::Issue(CompletionIssueKind::Invalid, None),
                "date_of_birth" => match age_from_dob(t, today()) {
                    None => FieldCheck::Issue(CompletionIssueKind::Invalid, None),
                    Some(age) if age < 18 => FieldCheck::Issue(CompletionIssueKind::Invalid, Some("minor".into())),
                    Some(_) => FieldCheck::Filled,
                },
                _ => FieldCheck::Filled,
            }
        }
        (FieldKind::Bool, Value::Bool(_)) => FieldCheck::Filled,
        (FieldKind::Number, Value::Num(n)) => {
            let n = *n;
            match key {
                "age" if is_child => {
                    // A child's age is a whole number in a plausible range, not the adult 18–120 range.
                    if !is_integer(n) || !(0.0..=60.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                "age" => {
                    if !is_integer(n) || !(18.0..=120.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                "children_count" => {
                    if !is_integer(n) || !(0.0..=50.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                "siblings_count" => {
                    if !is_integer(n) || !(0.0..=20.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                k if is_big5(k) => {
                    if !(4.0..=20.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                "height_cm" => {
                    if !(120.0..=230.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                "weight_kg" => {
                    if !(30.0..=250.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                "partner_age_min" | "partner_age_max" => {
                    if !is_integer(n) || !(18.0..=80.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                "partner_height_min" | "partner_height_max" => {
                    if !(120.0..=230.0).contains(&n) {
                        FieldCheck::Issue(CompletionIssueKind::Invalid, None)
                    } else {
                        FieldCheck::Filled
                    }
                }
                _ => FieldCheck::Filled,
            }
        }
        (FieldKind::Choice(_), Value::Text(_)) => FieldCheck::Filled,
        (FieldKind::MultiChoice(_), Value::List(items)) => {
            if items.is_empty() {
                FieldCheck::Issue(CompletionIssueKind::Blank, None)
            } else {
                FieldCheck::Filled
            }
        }
        _ => FieldCheck::Issue(CompletionIssueKind::Invalid, None),
    }
}

/// Validate one child row: every sub-field must be present and valid.
fn check_child_row(def: &crate::field::FieldDef, row: &BTreeMap<String, Value>, index: usize, issues: &mut Vec<CompletionIssue>) -> bool {
    use crate::field::FieldKind;
    let FieldKind::Records(subs) = &def.kind else { return false };
    let mut ok = true;
    let child_no = (index + 1).to_string();
    for sub in subs {
        match row.get(&sub.key) {
            None => {
                ok = false;
                issues.push(CompletionIssue::new(
                    &def.key,
                    CompletionIssueKind::IncompleteRecord,
                    Some(format!("child {child_no}: {}", sub.key)),
                ));
            }
            Some(v) => match check_scalar(&sub.key, sub, v, true) {
                FieldCheck::Filled => {}
                FieldCheck::Issue(kind, detail) => {
                    ok = false;
                    let detail = match detail {
                        Some(d) => format!("child {child_no}: {}: {d}", sub.key),
                        None => format!("child {child_no}: {}", sub.key),
                    };
                    issues.push(CompletionIssue::new(&def.key, kind, Some(detail)));
                }
            },
        }
    }
    ok
}

impl Profile {
    /// The single source of truth for profile completion: which required fields apply, which
    /// are filled with a valid value, and why the rest are not.
    pub fn completion_report(&self, registry: &crate::field::FieldRegistry, context: &CompletionContext) -> CompletionReport {
        let mut applicable = 0usize;
        let mut filled = 0usize;
        let mut issues: Vec<CompletionIssue> = vec![];

        let has_children = match self.get("has_children") {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        };
        let employment = match self.get("employment_status") {
            Some(Value::Text(t)) => Some(t.as_str()),
            _ => None,
        };
        let child_rows: Vec<BTreeMap<String, Value>> = match self.get("children") {
            Some(Value::Records(rows)) => rows.clone(),
            _ => vec![],
        };
        let any_big5_stored = registry.defs().any(|d| is_big5(&d.key) && self.fields.contains_key(&d.key));

        for def in registry.defs().filter(|d| d.required) {
            let key = def.key.as_str();

            // Applicability.
            let applies = if key == "children" {
                has_children == Some(true) || !child_rows.is_empty()
            } else if is_big5(key) {
                context.big5_applies || any_big5_stored
            } else if key == "occupation" {
                !matches!(employment, Some("unemployed" | "student" | "not_applicable"))
            } else {
                true
            };
            if !applies {
                continue;
            }
            applicable += 1;

            let value = self.get(key);

            if key == "children" {
                // Contradiction: child rows while has_children is explicitly false.
                if has_children == Some(false) && !child_rows.is_empty() {
                    issues.push(CompletionIssue::new("children", CompletionIssueKind::Contradiction, None));
                }
                if child_rows.is_empty() {
                    issues.push(CompletionIssue::new("children", CompletionIssueKind::Missing, None));
                    continue;
                }
                if child_rows.len() > 50 {
                    issues.push(CompletionIssue::new("children", CompletionIssueKind::Invalid, Some("too many entries (max 50)".into())));
                    continue;
                }
                // The number of stored rows must match children_count when has_children is true.
                if has_children == Some(true) {
                    if let Some(Value::Num(count)) = self.get("children_count") {
                        if is_integer(*count) && *count >= 1.0 && *count as usize != child_rows.len() {
                            issues.push(CompletionIssue::new(
                                "children",
                                CompletionIssueKind::CountMismatch,
                                Some(format!("count {} does not match {} child record(s)", *count as i64, child_rows.len())),
                            ));
                        }
                    }
                }
                let mut all_ok = true;
                for (i, row) in child_rows.iter().enumerate() {
                    all_ok &= check_child_row(def, row, i, &mut issues);
                }
                if all_ok {
                    filled += 1;
                }
                continue;
            }

            let Some(v) = value else {
                issues.push(CompletionIssue::new(key, CompletionIssueKind::Missing, None));
                continue;
            };

            if key == "children_count" {
                match check_scalar(key, def, v, false) {
                    FieldCheck::Issue(kind, detail) => {
                        issues.push(CompletionIssue::new(key, kind, detail));
                        continue;
                    }
                    FieldCheck::Filled => {}
                }
                let count = match v {
                    Value::Num(n) => *n,
                    _ => 0.0,
                };
                match has_children {
                    Some(false) => {
                        if count != 0.0 {
                            issues.push(CompletionIssue::new(key, CompletionIssueKind::CountMismatch, Some("expected 0 when has_children is false".into())));
                            continue;
                        }
                    }
                    Some(true) => {
                        if count < 1.0 {
                            issues.push(CompletionIssue::new(key, CompletionIssueKind::Invalid, Some("must be at least 1 when has_children is true".into())));
                            continue;
                        }
                        // A count/row mismatch is reported against `children` so the editor reopens there.
                    }
                    None => {
                        // has_children is itself reported missing below; the count may be any non-negative integer.
                    }
                }
                filled += 1;
                continue;
            }

            match check_scalar(key, def, v, false) {
                FieldCheck::Filled => filled += 1,
                FieldCheck::Issue(kind, detail) => issues.push(CompletionIssue::new(key, kind, detail)),
            }
        }

        // A photo is required for every profile, independently of the field registry.
        applicable += 1;
        if context.photo_count == 0 {
            issues.push(CompletionIssue::new("photos", CompletionIssueKind::Missing, None));
        } else {
            filled += 1;
        }
        let completeness = Some(filled as f64 / applicable as f64);
        CompletionReport { applicable, filled, completeness, issues }
    }
}
