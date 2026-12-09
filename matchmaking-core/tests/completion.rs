use matchmaking_core::profile::{Provenance, Value};
use matchmaking_core::*;
use std::collections::BTreeMap;

fn txt(s: &str) -> Value { Value::Text(s.into()) }
fn n(x: f64) -> Value { Value::Num(x) }

fn set(p: &mut Profile, k: &str, v: Value) {
    p.set(k, v, Provenance::User);
}

/// A profile that satisfies every required default field under the new policy: no children, no
/// Big Five questionnaire, so neither conditional group applies.
fn valid_profile() -> Profile {
    let mut p = Profile::new("x");
    for (k, v) in [
        ("full_name", txt("Sara Karimi")),
        ("gender", txt("female")),
        ("age", n(29.0)),
        ("date_of_birth", txt("1995-01-01")),
        ("height_cm", n(165.0)),
        ("weight_kg", n(60.0)),
        ("birthplace", txt("Shiraz")),
        ("birth_province", txt("Fars")),
        ("birth_city", txt("Shiraz")),
        ("city", txt("Shiraz")),
        ("province", txt("Fars")),
        ("family_origin", txt("Shiraz")),
        ("education", txt("bachelor")),
        ("occupation", txt("Nurse")),
        ("employment_status", txt("employed")),
        ("financial_situation", txt("stable")),
        ("religion", txt("Islam")),
        ("religiosity", txt("moderate")),
        ("marital_status", txt("never_married")),
        ("has_children", Value::Bool(false)),
        ("children_count", n(0.0)),
        ("accepts_children", Value::Bool(true)),
        ("siblings_count", n(2.0)),
        ("father_occupation", txt("Teacher")),
        ("mother_occupation", txt("Nurse")),
        ("smoking", txt("never")),
        ("health_notes", txt("None")),
        ("lifestyle_notes", txt("Active")),
        ("about", txt("I love hiking.")),
        ("telegram_username", txt("sara_k")),
        ("phone", txt("09123456789")),
    ] {
        set(&mut p, k, v);
    }
    p
}

fn issue_fields(report: &CompletionReport) -> Vec<&str> {
    report.issues.iter().map(|i| i.field.as_str()).collect()
}

fn photo_ctx() -> CompletionContext {
    CompletionContext { photo_count: 1, ..Default::default() }
}

fn big5_ctx() -> CompletionContext {
    CompletionContext { big5_applies: true, photo_count: 1 }
}

fn complete_row(age: f64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("gender".to_string(), txt("female")),
        ("age".to_string(), n(age)),
        ("custody".to_string(), txt("with_me")),
        ("living_arrangement".to_string(), txt("with_me")),
        ("notes".to_string(), txt("None")),
    ])
}

#[test]
fn a_fully_valid_profile_is_complete() {
    let reg = default_registry();
    let report = valid_profile().completion_report(&reg, &photo_ctx());
    assert!(report.issues.is_empty(), "{:?}", report.issues);
    assert_eq!(report.completeness, Some(1.0));
    assert_eq!(report.filled, report.applicable);
    assert!(report.is_complete());
}

#[test]
fn a_profile_without_a_photo_is_incomplete() {
    let reg = default_registry();
    let report = valid_profile().completion_report(&reg, &CompletionContext::default());
    assert!(!report.is_complete());
    assert!(report.issues.iter().any(|issue| issue.field == "photos"), "{:?}", report.issues);
}

#[test]
fn every_required_applicable_field_reports_a_missing_issue() {
    let reg = default_registry();
    let required: Vec<String> = reg
        .defs()
        .filter(|d| d.required)
        .map(|d| d.key.clone())
        .filter(|k| k != "children" && !k.starts_with("big5_"))
        .collect();
    assert!(required.len() > 20);
    for key in required {
        let mut p = valid_profile();
        p.fields.remove(&key);
        let report = p.completion_report(&reg, &photo_ctx());
        assert!(issue_fields(&report).contains(&key.as_str()), "{key} removal was not reported: {:?}", report.issues);
        assert!(report.completeness.unwrap() < 1.0, "{key}");
    }
}

#[test]
fn blank_or_whitespace_text_is_blank_not_filled() {
    let reg = default_registry();
    for blank in ["", "   ", "\t\n"] {
        let mut p = valid_profile();
        set(&mut p, "about", txt(blank));
        let report = p.completion_report(&reg, &photo_ctx());
        assert!(
            report.issues.iter().any(|i| i.field == "about" && i.kind == CompletionIssueKind::Blank),
            "{blank:?}: {:?}",
            report.issues
        );
    }
}

#[test]
fn invalid_choices_and_out_of_range_numbers_are_invalid() {
    let reg = default_registry();
    let cases: Vec<(&str, Value, CompletionIssueKind)> = vec![
        ("gender", txt("other"), CompletionIssueKind::Invalid),
        ("age", n(17.0), CompletionIssueKind::Invalid),
        ("age", n(121.0), CompletionIssueKind::Invalid),
        ("age", n(29.5), CompletionIssueKind::Invalid),
        ("siblings_count", n(31.0), CompletionIssueKind::Invalid),
        ("children_count", n(51.0), CompletionIssueKind::Invalid),
        ("height_cm", n(0.0), CompletionIssueKind::Invalid),
        ("weight_kg", n(-3.0), CompletionIssueKind::Invalid),
        ("date_of_birth", txt("not-a-date"), CompletionIssueKind::Invalid),
        ("date_of_birth", txt("2999-01-01"), CompletionIssueKind::Invalid),
        ("phone", txt("12"), CompletionIssueKind::Invalid),
        ("telegram_username", txt("ab"), CompletionIssueKind::Invalid),
    ];
    for (key, value, kind) in cases {
        let mut p = valid_profile();
        set(&mut p, key, value.clone());
        let report = p.completion_report(&reg, &photo_ctx());
        assert!(
            report.issues.iter().any(|i| i.field == key && i.kind == kind),
            "{key} = {value:?} was not {kind:?}: {:?}",
            report.issues
        );
    }
}

#[test]
fn false_and_zero_are_valid_filled_values() {
    let reg = default_registry();
    let mut p = valid_profile();
    set(&mut p, "has_children", Value::Bool(false));
    set(&mut p, "accepts_children", Value::Bool(false));
    set(&mut p, "children_count", n(0.0));
    set(&mut p, "siblings_count", n(0.0));
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(report.is_complete(), "{:?}", report.issues);
}

#[test]
fn children_are_conditional_and_require_exactly_the_count() {
    let reg = default_registry();

    // has_children = true with a matching count and complete rows
    let mut p = valid_profile();
    set(&mut p, "has_children", Value::Bool(true));
    set(&mut p, "children_count", n(2.0));
    set(&mut p, "children", Value::Records(vec![complete_row(4.0), complete_row(7.0)]));
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(report.is_complete(), "{:?}", report.issues);

    // count/row mismatch
    let mut p = valid_profile();
    set(&mut p, "has_children", Value::Bool(true));
    set(&mut p, "children_count", n(3.0));
    set(&mut p, "children", Value::Records(vec![complete_row(4.0), complete_row(7.0)]));
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(
        report.issues.iter().any(|i| i.field == "children" && i.kind == CompletionIssueKind::CountMismatch),
        "{:?}",
        report.issues
    );

    // count >= 1 but no rows
    let mut p = valid_profile();
    set(&mut p, "has_children", Value::Bool(true));
    set(&mut p, "children_count", n(1.0));
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(report.issues.iter().any(|i| i.field == "children" && i.kind == CompletionIssueKind::Missing), "{:?}", report.issues);

    // a row missing a subfield
    let mut p = valid_profile();
    set(&mut p, "has_children", Value::Bool(true));
    set(&mut p, "children_count", n(1.0));
    let mut row = complete_row(4.0);
    row.remove("custody");
    set(&mut p, "children", Value::Records(vec![row]));
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(
        report.issues.iter().any(|i| i.field == "children" && i.kind == CompletionIssueKind::IncompleteRecord),
        "{:?}",
        report.issues
    );

    // rows while has_children is false
    let mut p = valid_profile();
    set(&mut p, "has_children", Value::Bool(false));
    set(&mut p, "children", Value::Records(vec![complete_row(4.0)]));
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(
        report.issues.iter().any(|i| i.field == "children" && i.kind == CompletionIssueKind::Contradiction),
        "{:?}",
        report.issues
    );
}

#[test]
fn age_and_date_of_birth_are_independent_and_both_must_be_adult() {
    let reg = default_registry();
    // age 18 is valid even if date_of_birth implies a different age; no derivation or overwrite
    let mut p = valid_profile();
    set(&mut p, "age", n(18.0));
    set(&mut p, "date_of_birth", txt("2000-01-01"));
    assert!(p.completion_report(&reg, &photo_ctx()).is_complete());

    // a minor date of birth is invalid
    let mut p = valid_profile();
    let this_year = 2026;
    set(&mut p, "date_of_birth", txt(&format!("{}-01-01", this_year - 10)));
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(
        report.issues.iter().any(|i| i.field == "date_of_birth" && i.kind == CompletionIssueKind::Invalid),
        "{:?}",
        report.issues
    );

    // both missing are reported independently
    let mut p = valid_profile();
    p.fields.remove("age");
    p.fields.remove("date_of_birth");
    let report = p.completion_report(&reg, &photo_ctx());
    assert!(issue_fields(&report).contains(&"age"));
    assert!(issue_fields(&report).contains(&"date_of_birth"));
}

#[test]
fn big_five_is_required_only_when_applicable() {
    let reg = default_registry();
    // no questionnaire and no stored scores: complete without Big Five
    assert!(valid_profile().completion_report(&reg, &photo_ctx()).is_complete());

    // applicable: all five are required
    let ctx = big5_ctx();
    let report = valid_profile().completion_report(&reg, &ctx);
    let big5_issues = report.issues.iter().filter(|i| i.field.starts_with("big5_")).count();
    assert_eq!(big5_issues, 5, "{:?}", report.issues);

    // partial scores are incomplete
    let mut p = valid_profile();
    set(&mut p, "big5_extraversion", n(12.0));
    let report = p.completion_report(&reg, &ctx);
    assert!(!report.is_complete());
    assert_eq!(report.issues.iter().filter(|i| i.field.starts_with("big5_")).count(), 4);

    // all five valid scores complete the applicable group
    let mut p = valid_profile();
    for k in ["big5_extraversion", "big5_agreeableness", "big5_conscientiousness", "big5_neuroticism", "big5_openness"] {
        set(&mut p, k, n(12.0));
    }
    assert!(p.completion_report(&reg, &ctx).is_complete());

    // a stored score makes Big Five applicable even without questionnaire context
    let mut p = valid_profile();
    set(&mut p, "big5_openness", n(12.0));
    let report = p.completion_report(&reg, &photo_ctx());
    assert_eq!(report.issues.iter().filter(|i| i.field.starts_with("big5_")).count(), 4);
}
