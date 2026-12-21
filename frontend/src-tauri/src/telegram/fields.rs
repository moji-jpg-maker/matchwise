//! Field editing shared by the candidate and the staff bots: reading a typed answer and drawing the option
//! keyboards. The candidate's `/edit` wizard and the staff oversight editor both go through here, so a value is
//! parsed and an option is labelled the same way whichever bot asks.
//!
//! Nothing here touches the database. The caller supplies a callback builder so each bot keeps its own callback
//! namespace (`edit:…` for the candidate, `pf:…` for the staff bot).

use matchmaking_core::{FieldDef, FieldKind, Locale, Value};

use super::render;
use super::types::{button, InlineButton, Keyboard, Reply};

/// Collapse Arabic/Persian digits to ASCII and use `.` as the decimal separator.
pub(crate) fn normalize_digits(text: &str) -> String {
    text.chars()
        .filter_map(|ch| match ch {
            '۰'..='۹' => char::from_digit(ch as u32 - '۰' as u32, 10),
            '٠'..='٩' => char::from_digit(ch as u32 - '٠' as u32, 10),
            '٫' | ',' => Some('.'),
            '٬' => None,
            other => Some(other),
        })
        .collect()
}

pub(crate) fn rows(buttons: Vec<InlineButton>, per_row: usize) -> Keyboard {
    buttons.chunks(per_row).map(|c| c.to_vec()).collect()
}

fn pretty(s: &str) -> String {
    s.replace('_', " ")
}

/// Human wording for one stored option key, using the field's Persian labels when it has them.
pub(crate) fn option_label(def: &FieldDef, option: &str, loc: Locale) -> String {
    def.option_label_for(option, loc)
}

pub(crate) fn parse_number(text: &str) -> Option<f64> {
    normalize_digits(text.trim()).parse::<f64>().ok().filter(|n| n.is_finite())
}

fn parse_bool_word(text: &str) -> Option<bool> {
    match text.trim().to_lowercase().as_str() {
        "yes" | "y" | "true" | "1" | "۱" | "بله" | "بلی" | "آره" | "اره" => Some(true),
        "no" | "n" | "false" | "0" | "۰" | "خیر" | "نه" => Some(false),
        _ => None,
    }
}

/// Free-text fields where "None / not applicable" is a real, storable answer.
const NOT_APPLICABLE_FIELDS: &[&str] = &[
    "health_notes", "lifestyle_notes", "financial_situation", "religion", "occupation", "father_occupation",
    "mother_occupation",
];

pub(crate) fn has_not_applicable(key: &str) -> bool {
    NOT_APPLICABLE_FIELDS.contains(&key)
}

pub(crate) fn not_applicable_phrase(loc: Locale) -> &'static str {
    loc.pick("None / not applicable", "هیچ‌کدام / نامرتبط")
}

/// Read a typed answer for one field. `None` means it could not be understood.
pub(crate) fn parse_typed(def: &FieldDef, text: &str) -> Option<Value> {
    let t = text.trim();
    if def.key == "date_of_birth" {
        return matchmaking_core::jalaali::parse_date_input(t).map(Value::Text);
    }
    match &def.kind {
        FieldKind::Number => {
            let parsed = if def.key == "siblings_count" { matchmaking_core::siblings_in(t) } else { parse_number(t) };
            parsed.map(|mut n| {
                // A height typed in metres (`1.79`) is accepted as centimetres.
                if def.key == "height_cm" && n > 0.0 && n < 10.0 {
                    n *= 100.0;
                }
                Value::Num(n)
            })
        }
        FieldKind::Text => (t.chars().count() <= 500).then(|| Value::Text(t.to_string())),
        FieldKind::Bool => parse_bool_word(t).map(Value::Bool),
        FieldKind::Choice(opts) => opts
            .iter()
            .find(|o| {
                pretty(o).eq_ignore_ascii_case(t)
                    || o.eq_ignore_ascii_case(t)
                    || def.option_label_for(o, Locale::Fa).eq_ignore_ascii_case(t)
                    || def.option_label_for(o, Locale::En).eq_ignore_ascii_case(t)
            })
            .map(|o| Value::Text(o.clone())),
        FieldKind::MultiChoice(opts) => {
            let picked: Option<Vec<String>> = t
                .split([',', '،'])
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .map(|p| {
                    opts.iter()
                        .find(|o| {
                            pretty(o).eq_ignore_ascii_case(p)
                                || o.eq_ignore_ascii_case(p)
                                || def.option_label_for(o, Locale::Fa).eq_ignore_ascii_case(p)
                                || def.option_label_for(o, Locale::En).eq_ignore_ascii_case(p)
                        })
                        .cloned()
                })
                .collect();
            picked.filter(|v| !v.is_empty()).map(Value::List)
        }
        FieldKind::Records(_) => None,
    }
}

/// The question message for one field. `callback` maps a short action (`skip`, `c:0`, `m:1`, `b:1`, `na`, `done`,
/// `back`, `exit`) to the caller's full callback data. `wizard`, `note` and `skip_all` shape the candidate flows;
/// the staff editor passes `false`, `None`, `false`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ask_field_opts(
    chat_id: i64,
    loc: Locale,
    def: &FieldDef,
    selected: &[String],
    wizard: bool,
    note: Option<String>,
    skip_all: bool,
    callback: &dyn Fn(&str) -> String,
) -> Reply {
    let cb = |data: &str| callback(data);
    let mut text = String::new();
    if let Some(note) = note {
        text.push_str(&note);
        text.push('\n');
    }
    let label = match def.key.as_str() {
        "phone" => render::contact_request_text(loc),
        "family_origin" => format!(
            "{}{}",
            def.label_for(loc),
            loc.pick("(Lur, Fars, Kurd, Turk, Azeri, Baluch, ...)", "(لر، فارس، کرد، ترک، آذری، بلوچ،‌...)")
        ),
        _ => def.label_for(loc).to_string(),
    };
    text.push_str(&format!("<b>{}</b>\n", render::esc(&label)));
    // A short hint only where it helps.
    let hint = match def.key.as_str() {
        "date_of_birth" => Some(loc.pick("For example 1370/5/5 or 1991-07-27.", "مثلاً ۱۳۷۰/۵/۵ یا ۱۹۹۱-۰۷-۲۷.")),
        "height_cm" => Some(loc.pick("In centimetres.", "به سانتی‌متر.")),
        "siblings_count" => Some(loc.pick("For example 2 sisters and 1 brother.", "مثلاً ۲ خواهر و ۱ برادر")),
        "partner_age_min" | "partner_height_min" => Some(loc.pick("For example 25 to 32.", "مثلاً ۲۵ تا ۳۲.")),
        _ => None,
    };
    if let Some(hint) = hint {
        text.push_str(&format!("<i>{}</i>\n", render::esc(hint)));
    }
    let partner = def.key.starts_with("partner_");
    let partner_skip = |kb: &mut Keyboard| {
        if partner {
            kb.push(vec![button(render::not_important_button(loc), cb("skip"))]);
        }
    };
    let partner_skip_all = |kb: &mut Keyboard| {
        if skip_all && partner {
            kb.push(vec![button(loc.pick("Skip all of these", "همه را رد کن"), cb("skipsec"))]);
        }
    };
    let wizard_nav = |kb: &mut Keyboard| {
        kb.push(vec![button(render::back_button(loc), cb("back")), button(loc.pick("Skip", "رد کردن"), cb("skip")), button(render::exit_wizard_button(loc), cb("exit"))]);
    };
    match &def.kind {
        FieldKind::Choice(opts) => {
            let mut kb = rows(opts.iter().enumerate().map(|(i, o)| button(option_label(def, o, loc), cb(&format!("c:{i}")))).collect(), 2);
            if wizard {
                partner_skip(&mut kb);
                partner_skip_all(&mut kb);
                wizard_nav(&mut kb);
            } else {
                partner_skip_all(&mut kb);
            }
            Reply::with_keyboard(chat_id, text, kb)
        }
        FieldKind::MultiChoice(opts) => {
            let mut kb = rows(
                opts.iter()
                    .enumerate()
                    .map(|(i, o)| button(format!("{}{}", if selected.contains(o) { "✓ " } else { "" }, option_label(def, o, loc)), cb(&format!("m:{i}"))))
                    .collect(),
                2,
            );
            if wizard {
                kb.push(vec![button(loc.pick("Save choices", "ذخیره گزینه‌ها"), cb("done"))]);
                partner_skip(&mut kb);
                partner_skip_all(&mut kb);
                wizard_nav(&mut kb);
            } else {
                kb.push(vec![button(loc.pick("Save choices", "ذخیره گزینه‌ها"), cb("done"))]);
                partner_skip_all(&mut kb);
            }
            Reply::with_keyboard(chat_id, text, kb)
        }
        FieldKind::Bool => {
            let mut kb = vec![vec![button(loc.pick("Yes", "بله"), cb("b:1")), button(loc.pick("No", "خیر"), cb("b:0"))]];
            if wizard {
                partner_skip(&mut kb);
                partner_skip_all(&mut kb);
                wizard_nav(&mut kb);
            } else {
                partner_skip_all(&mut kb);
            }
            Reply::with_keyboard(chat_id, text, kb)
        }
        FieldKind::Number => {
            let mut kb = vec![];
            if wizard {
                partner_skip(&mut kb);
                partner_skip_all(&mut kb);
                wizard_nav(&mut kb);
            } else {
                partner_skip_all(&mut kb);
            }
            Reply::with_keyboard(chat_id, text, kb)
        }
        _ => {
            let mut kb = vec![];
            if wizard {
                partner_skip(&mut kb);
                partner_skip_all(&mut kb);
                wizard_nav(&mut kb);
            } else {
                if has_not_applicable(&def.key) {
                    kb.push(vec![button(not_applicable_phrase(loc), cb("na"))]);
                }
                partner_skip_all(&mut kb);
            }
            Reply::with_keyboard(chat_id, text, kb)
        }
    }
}
