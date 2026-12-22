//! The home menu and its callback tokens.

use matchmaking_core::Locale;

use super::access::{can, Area, Role};
use super::render;
use crate::telegram::types::{button, Keyboard};
use crate::telegram::bottom_menu::Entry;

pub(crate) const ENTRIES: &[Entry] = &[
    Entry { key: "profiles", command: "find", en: "Profiles", fa: "پروفایل‌ها", aliases: &[] },
    Entry { key: "intake", command: "intake", en: "Intake", fa: "ورودی‌ها", aliases: &[] },
    Entry { key: "matches", command: "matches", en: "Matches", fa: "تطبیق‌ها", aliases: &[] },
    Entry { key: "inbox", command: "inbox", en: "Inbox", fa: "صندوق پیام", aliases: &[] },
    Entry { key: "agent", command: "agent", en: "Agent", fa: "دستیار هوشمند", aliases: &[] },
    Entry { key: "settings", command: "settings", en: "Settings", fa: "تنظیمات", aliases: &[] },
    Entry { key: "ops", command: "ops", en: "Ops", fa: "عملیات", aliases: &[] },
];

pub(crate) fn entries(role: Role) -> impl Iterator<Item = &'static Entry> {
    ENTRIES.iter().filter(move |entry| Area::parse(entry.key).is_some_and(|area| area.built() && can(role, area)))
}

/// The areas a role sees in the home menu.
pub fn areas_for(role: Role) -> Vec<Area> {
    entries(role).filter_map(|entry| Area::parse(entry.key)).collect()
}

pub fn home_keyboard(locale: Locale, role: Role) -> Keyboard {
    let buttons: Vec<_> = areas_for(role)
        .into_iter()
        .filter(|area| matches!(area, Area::Intake | Area::Inbox))
        .map(|area| button(render::area_label(locale, area), format!("home:open:{}", area.as_str())))
        .collect();
    let mut rows: Keyboard = buttons.chunks(2).map(|row| row.to_vec()).collect();
    rows.push(vec![button(locale.pick("Export", "خروجی"), "ex:warn")]);
    rows
}

/// The owner's `/ops` menu.
pub fn ops_keyboard(locale: Locale) -> Keyboard {
    let actions = ["status", "pause", "resume", "spend", "digest", "reload", "doctor"];
    let buttons: Vec<_> = actions
        .iter()
        .map(|action| button(render::ops_button(locale, action), format!("ops:{action}")))
        .collect();
    let mut rows: Keyboard = buttons.chunks(2).map(|row| row.to_vec()).collect();
    rows.push(vec![button(render::back_label(locale), "home:back")]);
    rows
}
