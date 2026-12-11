//! The home menu and its callback tokens.

use matchmaking_core::Locale;

use super::access::{can, Area, Role};
use super::render;
use crate::telegram::types::{button, Keyboard};

/// The areas a role sees in the home menu.
pub fn areas_for(role: Role) -> Vec<Area> {
    let mut areas = vec![Area::Profiles, Area::Intake, Area::Matches, Area::Inbox, Area::Agent];
    if can(role, Area::Settings) {
        areas.push(Area::Settings);
    }
    if can(role, Area::Ops) {
        areas.push(Area::Ops);
    }
    areas
}

pub fn home_keyboard(locale: Locale, role: Role) -> Keyboard {
    let buttons: Vec<_> = areas_for(role)
        .into_iter()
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
