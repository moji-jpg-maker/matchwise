//! Starter field set from the product plan. Matchmakers can add, edit, or hide fields at runtime;
//! this is only the seed used for a new organization.

use crate::expr::{CmpOp, Expr, Operand, Side};
use crate::field::{FieldDef, FieldKind, FieldRegistry};
use crate::profile::Value;
use crate::rules::{Rule, RuleKind, RuleScope, RuleSet};
use std::collections::BTreeMap;

fn f(key: &str, label: &str, label_fa: &str, kind: FieldKind, sensitive: bool, required: bool) -> FieldDef {
    FieldDef { key: key.into(), label: label.into(), label_fa: Some(label_fa.into()), option_labels_fa: None, kind, derived: false, sensitive, required }
}

fn labels(pairs: &[(&str, &str)]) -> Option<BTreeMap<String, String>> {
    Some(pairs.iter().map(|(key, label)| ((*key).to_string(), (*label).to_string())).collect())
}

fn fc(
    key: &str,
    label: &str,
    label_fa: &str,
    opts: &[&str],
    opts_fa: &[(&str, &str)],
    sensitive: bool,
    required: bool,
) -> FieldDef {
    let mut def = f(key, label, label_fa, choice(opts), sensitive, required);
    def.option_labels_fa = labels(opts_fa);
    def
}

fn derived(mut def: FieldDef) -> FieldDef {
    def.derived = true;
    def
}

fn fmc(
    key: &str,
    label: &str,
    label_fa: &str,
    opts: &[&str],
    opts_fa: &[(&str, &str)],
    sensitive: bool,
    required: bool,
) -> FieldDef {
    let kind = FieldKind::MultiChoice(opts.iter().map(|s| s.to_string()).collect());
    let mut def = f(key, label, label_fa, kind, sensitive, required);
    def.option_labels_fa = labels(opts_fa);
    def
}

fn choice(opts: &[&str]) -> FieldKind {
    FieldKind::Choice(opts.iter().map(|s| s.to_string()).collect())
}

pub fn default_registry() -> FieldRegistry {
    use FieldKind::*;
    let mut r = FieldRegistry::new();
    for d in [
        f("full_name", "Full name", "نام و نام خانوادگی", Text, true, true),
        fc("gender", "Gender", "جنسیت", &["female", "male"], &[("female", "زن"), ("male", "مرد")], false, true),
        derived(f("age", "Age", "سن", Number, false, true)),
        f("date_of_birth", "Date of birth (YYYY-MM-DD)", "تاریخ تولد", Text, false, true),
        f("height_cm", "Height (cm)", "قد", Number, false, true),
        f("weight_kg", "Weight (kg)", "وزن", Number, false, true),
        f("birthplace", "Birthplace", "محل تولد", Text, false, false),
        f("birth_province", "Birth province", "استان محل تولد", Text, false, true),
        f("birth_city", "Birth city or village", "شهر یا روستای محل تولد", Text, false, true),
        f("city", "Current city", "شهر یا روستای محل سکونت", Text, false, true),
        f("province", "Province / region", "استان محل سکونت", Text, false, true),
        f("family_origin", "Family origin", "اصالت", Text, false, true),
        fc(
            "education",
            "Education level",
            "تحصیلات",
            &["secondary", "diploma", "associate", "bachelor", "master", "doctorate", "other"],
            &[
                ("secondary", "متوسطه"),
                ("diploma", "دیپلم"),
                ("associate", "کاردانی یا فوق دیپلم"),
                ("bachelor", "کارشناسی"),
                ("master", "کارشناسی ارشد"),
                ("doctorate", "دکتری"),
                ("other", "سایر"),
            ],
            false,
            true,
        ),
        f("occupation", "Occupation", "وضعیت و نوع شغل", Text, false, true),
        fc(
            "employment_status",
            "Employment status",
            "وضعیت اشتغال",
            &["employed", "self_employed", "student", "unemployed", "retired", "not_applicable"],
            &[
                ("employed", "شاغل"),
                ("self_employed", "خودشاغل"),
                ("student", "دانشجو"),
                ("unemployed", "بیکار"),
                ("retired", "بازنشسته"),
                ("not_applicable", "هیچ‌کدام"),
            ],
            false,
            true,
        ),
        f("financial_situation", "Financial situation", "توضیحاتی در مورد شرایط مالی خودم", Text, false, true),
        f("religion", "Religion", "دین", Text, false, true),
        fc(
            "religiosity",
            "Religious observance",
            "اعتقادات مذهبی",
            &["low", "moderate", "high", "not_applicable"],
            &[("low", "کم"), ("moderate", "متوسط"), ("high", "زیاد"), ("not_applicable", "هیچ‌کدام")],
            false,
            true,
        ),
        fc(
            "marital_status",
            "Marriage history",
            "سابقه ازدواج",
            &["never_married", "divorced", "widowed", "separated"],
            &[
                ("never_married", "هرگز ازدواج نکرده"),
                ("divorced", "جدا شده"),
                ("widowed", "بیوه"),
                ("separated", "جدا زندگی می‌کند"),
            ],
            false,
            true,
        ),
        f("has_children", "Has children", "فرزند دارد", Bool, false, true),
        derived(f("children_count", "Number of children", "تعداد فرزند", Number, false, true)),
        f("children", "Children (details)", "فرزندان (جزئیات)", Records(vec![
            fc("gender", "Gender", "جنسیت", &["female", "male"], &[("female", "دختر"), ("male", "پسر")], false, true),
            f("age", "Age", "سن", Number, false, true),
            fc(
                "custody",
                "Custody",
                "حضانت",
                &["with_me", "shared", "with_other_parent", "other"],
                &[("with_me", "با من"), ("shared", "مشترک"), ("with_other_parent", "با والد دیگر"), ("other", "سایر")],
                false,
                true,
            ),
            fc(
                "living_arrangement",
                "Currently living",
                "محل زندگی فعلی",
                &["with_me", "with_other_parent", "boarding_or_school", "independent", "other"],
                &[
                    ("with_me", "با من"),
                    ("with_other_parent", "با والد دیگر"),
                    ("boarding_or_school", "خوابگاه یا مدرسه"),
                    ("independent", "مستقل"),
                    ("other", "سایر"),
                ],
                false,
                true,
            ),
            f("notes", "Other circumstances", "سایر شرایط", Text, false, true),
        ]), false, true),
        f("accepts_children", "Accepts a partner's children", "فرزندان همسر را می‌پذیرد", Bool, false, true),
        f("siblings_count", "Number of siblings", "تعداد خواهر و برادر", Number, false, true),
        f("father_occupation", "Father's occupation", "شغل پدر", Text, false, true),
        f("mother_occupation", "Mother's occupation", "شغل مادر", Text, false, true),
        fc(
            "smoking",
            "Smoking",
            "میزان استفاده از سیگار",
            &["never", "occasionally", "regularly"],
            &[("never", "هرگز"), ("occasionally", "گاهی"), ("regularly", "منظم")],
            false,
            true,
        ),
        f("health_notes", "Health information", "وضعیت سلامتی شما", Text, false, true),
        f("lifestyle_notes", "Lifestyle", "سبک زندگی", Text, false, true),
        f("about", "About / free-text profile", "مشخصات روانشناختی خودم", Text, false, true),
        f("partner_age_min", "Partner's minimum age", "حداقل سن همسر", Number, false, false),
        f("partner_age_max", "Partner's maximum age", "حداکثر سن همسر", Number, false, false),
        f("partner_height_min", "Partner's minimum height (cm)", "حداقل قد همسر", Number, false, false),
        f("partner_height_max", "Partner's maximum height (cm)", "حداکثر قد همسر", Number, false, false),
        fc(
            "partner_min_education",
            "Partner's minimum education",
            "حداقل تحصیلات همسر",
            &["secondary", "diploma", "associate", "bachelor", "master", "doctorate", "other"],
            &[
                ("secondary", "متوسطه"),
                ("diploma", "دیپلم"),
                ("associate", "کاردانی یا فوق دیپلم"),
                ("bachelor", "کارشناسی"),
                ("master", "کارشناسی ارشد"),
                ("doctorate", "دکتری"),
                ("other", "سایر"),
            ],
            false,
            false,
        ),
        fmc(
            "partner_marital_status",
            "Accepted marriage history",
            "وضعیت تأهل قابل قبول",
            &["never_married", "divorced", "widowed", "separated"],
            &[
                ("never_married", "هرگز ازدواج نکرده"),
                ("divorced", "جدا شده"),
                ("widowed", "بیوه"),
                ("separated", "جدا زندگی می‌کند"),
            ],
            false,
            false,
        ),
        f("partner_accepts_children", "Partner must accept your children", "همسرتان باید فرزندان شما را بپذیرد؟", Bool, false, false),
        f("partner_location", "Partner's location", "شهر یا محل سکونت همسر", Text, false, false),
        fc(
            "partner_religiosity",
            "Partner's religious observance",
            "اعتقادات مذهبی همسر",
            &["low", "moderate", "high", "not_applicable"],
            &[("low", "کم"), ("moderate", "متوسط"), ("high", "زیاد"), ("not_applicable", "هیچ‌کدام")],
            false,
            false,
        ),
        fc(
            "partner_smoking",
            "Partner's smoking",
            "مصرف سیگار همسر",
            &["never", "occasionally", "regularly"],
            &[("never", "هرگز"), ("occasionally", "گاهی"), ("regularly", "منظم")],
            false,
            false,
        ),
        f("partner_preferences", "Partner preferences", "مشخصاتی که تمایل دارم همسرم داشته باشد", Text, false, false),
        f("telegram_username", "Telegram username", "آی دی من در تلگرام", Text, true, true),
        f("profile_completed_at", "Profile completed at", "تاریخ تکمیل این پروفایل", Text, false, false),
        f("phone", "Primary phone", "شماره خط اصلی من", Text, true, true),
        f("big5_extraversion", "Extraversion (Mini-IPIP, 4-20)", "برون‌گرایی (Mini-IPIP، ۴ تا ۲۰)", Number, false, true),
        f("big5_agreeableness", "Agreeableness (Mini-IPIP, 4-20)", "توافق‌پذیری (Mini-IPIP، ۴ تا ۲۰)", Number, false, true),
        f("big5_conscientiousness", "Conscientiousness (Mini-IPIP, 4-20)", "وظیفه‌شناسی (Mini-IPIP، ۴ تا ۲۰)", Number, false, true),
        f("big5_neuroticism", "Neuroticism (Mini-IPIP, 4-20)", "روان‌رنجوری (Mini-IPIP، ۴ تا ۲۰)", Number, false, true),
        f("big5_openness", "Intellect / imagination (Mini-IPIP, 4-20)", "هوش و خیال‌پردازی (Mini-IPIP، ۴ تا ۲۰)", Number, false, true),
    ] {
        r.register(d);
    }
    r
}

fn fld(of: Side, key: &str) -> Operand {
    Operand::Field { of, key: key.into() }
}

#[cfg(test)]
mod locale_tests {
    use super::*;
    use crate::locale::Locale;

    #[test]
    fn every_default_field_has_a_persian_label() {
        for def in default_registry().defs() {
            let persian = def.label_for(Locale::Fa);
            assert_ne!(persian, def.label, "{} has no Persian label", def.key);
            if let FieldKind::Records(subs) = &def.kind {
                for sub in subs {
                    assert_ne!(sub.label_for(Locale::Fa), sub.label, "{}.{} has no Persian label", def.key, sub.key);
                }
            }
        }
    }

    #[test]
    fn canonical_persian_labels_match_the_template() {
        let reg = default_registry();
        let expected = [
            ("full_name", "نام و نام خانوادگی"),
            ("age", "سن"),
            ("date_of_birth", "تاریخ تولد"),
            ("education", "تحصیلات"),
            ("occupation", "وضعیت و نوع شغل"),
            ("height_cm", "قد"),
            ("weight_kg", "وزن"),
            ("religiosity", "اعتقادات مذهبی"),
            ("marital_status", "سابقه ازدواج"),
            ("children_count", "تعداد فرزند"),
            ("siblings_count", "تعداد خواهر و برادر"),
            ("father_occupation", "شغل پدر"),
            ("mother_occupation", "شغل مادر"),
            ("birthplace", "محل تولد"),
            ("birth_province", "استان محل تولد"),
            ("birth_city", "شهر یا روستای محل تولد"),
            ("family_origin", "اصالت"),
            ("health_notes", "وضعیت سلامتی شما"),
            ("smoking", "میزان استفاده از سیگار"),
            ("financial_situation", "توضیحاتی در مورد شرایط مالی خودم"),
            ("city", "شهر یا روستای محل سکونت"),
            ("province", "استان محل سکونت"),
            ("about", "مشخصات روانشناختی خودم"),
            ("partner_preferences", "مشخصاتی که تمایل دارم همسرم داشته باشد"),
            ("phone", "شماره خط اصلی من"),
            ("telegram_username", "آی دی من در تلگرام"),
            ("profile_completed_at", "تاریخ تکمیل این پروفایل"),
        ];
        assert_eq!(expected.len(), 27);
        for (key, label) in expected {
            let def = reg.get(key).unwrap_or_else(|| panic!("{key} is not a default field"));
            assert_eq!(def.label_fa.as_deref(), Some(label), "{key}");
        }
    }

    #[test]
    fn custom_field_falls_back_to_its_only_label() {
        let def = FieldDef {
            key: "x".into(),
            label: "Hobby".into(),
            label_fa: None,
            option_labels_fa: None,
            kind: FieldKind::Text,
            derived: false,
            sensitive: false,
            required: false,
        };
        assert_eq!(def.label_for(Locale::Fa), "Hobby");
        let json = r#"{"key":"x","label":"Hobby","kind":"text"}"#;
        assert!(serde_json::from_str::<FieldDef>(json).is_ok());
    }

    #[test]
    fn every_default_choice_option_has_a_persian_label() {
        fn check(def: &FieldDef) {
            match &def.kind {
                FieldKind::Choice(opts) | FieldKind::MultiChoice(opts) => {
                    for opt in opts {
                        let label = def.option_label_for(opt, Locale::Fa);
                        assert_ne!(label, opt.replace('_', " "), "{}.{opt} has no Persian option label", def.key);
                    }
                }
                FieldKind::Records(subs) => subs.iter().for_each(check),
                _ => {}
            }
        }
        for def in default_registry().defs() {
            check(def);
        }
    }

    #[test]
    fn unlabeled_option_falls_back_to_a_spaced_key() {
        let def = FieldDef {
            key: "x".into(),
            label: "X".into(),
            label_fa: None,
            option_labels_fa: None,
            kind: choice(&["self_employed"]),
            derived: false,
            sensitive: false,
            required: false,
        };
        assert_eq!(def.option_label_for("self_employed", Locale::Fa), "self employed");
    }
}

fn lit(v: Value) -> Operand {
    Operand::Lit { value: v }
}

fn eq(l: Operand, r: Operand) -> Expr {
    Expr::Cmp { left: l, cmp: CmpOp::Eq, right: r }
}

/// Persian wording of the starter rules' descriptions, by rule id. `None` for rules the matchmaker wrote.
pub fn default_rule_description_fa(rule_id: &str) -> Option<&'static str> {
    Some(match rule_id {
        "kids" => "اگر یکی از دو نفر فرزند دارد، شریک او باید فرزند را بپذیرد",
        "age_gap" => "اختلاف سنی حداکثر ۸ سال",
        "same_city" => "ساکن یک شهر باشند",
        "religion_aligned" => "هم‌دین بودن، وقتی هر دو بسیار مقید هستند",
        "age_window_example" => "نمونه: وقتی متقاضی ۲۵ تا ۳۰ ساله است، شریک باید ۰ تا ۸ سال بزرگ‌تر باشد",
        "religiosity_close" => "سطح مشابه پایبندی دینی",
        "smoking_match" => "عادت‌های مشابه درباره سیگار",
        "education_match" => "سطح تحصیلات یکسان",
        "personality_similar_conscientiousness_example" => "نمونه (شواهد ضعیف): وظیفه‌شناسی مشابه (حداکثر ۴ امتیاز اختلاف)",
        "personality_partner_calm_example" => "نمونه (اثر کوچک): شریک روان‌رنجوری بالا ندارد (۱۲ یا کمتر)",
        _ => return None,
    })
}

/// Starter rule set shown to a new organization. It demonstrates the rule features (conditional rules,
/// directional rules, groups, an example that is switched off) and is meant to be edited.
pub fn default_ruleset() -> RuleSet {
    let mut kids = Rule::new(
        "kids",
        "If one person has children, the partner must accept children",
        RuleKind::Hard,
        1.0,
        eq(fld(Side::B, "accepts_children"), lit(Value::Bool(true))),
    );
    kids.when = Some(eq(fld(Side::A, "has_children"), lit(Value::Bool(true))));
    kids.scope = RuleScope::Directional;
    kids.group = Some("children".into());
    kids.priority = 100;

    let mut age_gap = Rule::new(
        "age_gap",
        "Ages within 8 years of each other",
        RuleKind::Soft,
        2.0,
        Expr::Between {
            value: fld(Side::B, "age"),
            lo: Operand::Offset { base: Box::new(fld(Side::A, "age")), by: -8.0 },
            hi: Operand::Offset { base: Box::new(fld(Side::A, "age")), by: 8.0 },
        },
    );
    age_gap.group = Some("age_life_stage".into());
    age_gap.priority = 20;

    let mut city = Rule::new("same_city", "Live in the same city", RuleKind::Soft, 2.0, eq(fld(Side::A, "city"), fld(Side::B, "city")));
    city.group = Some("geography".into());
    city.priority = 10;

    let mut religion = Rule::new(
        "religion_aligned",
        "Same religion when both are highly observant",
        RuleKind::Soft,
        3.0,
        eq(fld(Side::A, "religion"), fld(Side::B, "religion")),
    );
    religion.when = Some(Expr::And {
        args: vec![
            eq(fld(Side::A, "religiosity"), lit(Value::Text("high".into()))),
            eq(fld(Side::B, "religiosity"), lit(Value::Text("high".into()))),
        ],
    });
    religion.group = Some("religion".into());
    religion.priority = 30;

    // Example from the product plan, disabled by default because it excludes many pairs.
    let mut window = Rule::new(
        "age_window_example",
        "Example: when a candidate is 25-30, the partner must be 0-8 years older",
        RuleKind::Hard,
        1.0,
        Expr::Between {
            value: fld(Side::B, "age"),
            lo: fld(Side::A, "age"),
            hi: Operand::Offset { base: Box::new(fld(Side::A, "age")), by: 8.0 },
        },
    );
    window.when = Some(Expr::Between { value: fld(Side::A, "age"), lo: lit(Value::Num(25.0)), hi: lit(Value::Num(30.0)) });
    window.scope = RuleScope::Directional;
    window.group = Some("age_life_stage".into());
    window.enabled = false;

    let mut observance = Rule::new(
        "religiosity_close",
        "Similar level of religious observance",
        RuleKind::Soft,
        2.0,
        eq(fld(Side::A, "religiosity"), fld(Side::B, "religiosity")),
    );
    observance.group = Some("religion".into());
    observance.priority = 25;

    let mut smoking = Rule::new("smoking_match", "Same smoking habits", RuleKind::Soft, 1.0, eq(fld(Side::A, "smoking"), fld(Side::B, "smoking")));
    smoking.group = Some("lifestyle".into());
    smoking.priority = 5;

    let mut education = Rule::new("education_match", "Same education level", RuleKind::Soft, 1.0, eq(fld(Side::A, "education"), fld(Side::B, "education")));
    education.group = Some("financial_practical".into());

    // Personality rules ship switched off. Research finds that how similar two people's trait scores are predicts
    // satisfaction very little (see the Mini-IPIP evidence record), so the matchmaker decides whether to use them.
    let mut similar_c = Rule::new(
        "personality_similar_conscientiousness_example",
        "Example (weak evidence): similar conscientiousness (within 4 points)",
        RuleKind::Soft,
        1.0,
        Expr::Between {
            value: fld(Side::B, "big5_conscientiousness"),
            lo: Operand::Offset { base: Box::new(fld(Side::A, "big5_conscientiousness")), by: -4.0 },
            hi: Operand::Offset { base: Box::new(fld(Side::A, "big5_conscientiousness")), by: 4.0 },
        },
    );
    similar_c.group = Some("personality".into());
    similar_c.enabled = false;

    let mut calm = Rule::new(
        "personality_partner_calm_example",
        "Example (small effect): partner is not high in neuroticism (12 or below)",
        RuleKind::Soft,
        1.0,
        Expr::Cmp { left: fld(Side::B, "big5_neuroticism"), cmp: CmpOp::Le, right: lit(Value::Num(12.0)) },
    );
    calm.group = Some("personality".into());
    calm.scope = RuleScope::Directional;
    calm.enabled = false;

    RuleSet::new("Default program", 1, vec![kids, age_gap, city, religion, observance, smoking, education, window, similar_c, calm])
}
