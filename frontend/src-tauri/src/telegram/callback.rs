//! Candidate callback wire format. Staff routing remains separate.

use matchmaking_core::{Locale, MatchStatus};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Callback<'a> {
    Chat(&'a str),
    Claim(&'a str),
    Consent(&'a str),
    Edit(&'a str),
    Forget(&'a str),
    Home(&'a str),
    Page { list: &'a str, page: usize },
    Intro(&'a str),
    Language(Locale),
    MatchOpen(&'a str),
    Outcome(&'a str),
    Photo(&'a str),
    Preference(&'a str),
    Questionnaire(&'a str),
    Registration(&'a str),
    Settings(&'a str),
    Unlink(&'a str),
    Undo(&'a str),
    Confirm(Confirmation<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Confirmation<'a> {
    Decline { id: &'a str, status: MatchStatus },
    End { id: &'a str, status: MatchStatus },
    Stop { id: &'a str, status: MatchStatus },
    Photo { id: &'a str, version: &'a str },
    Preference { id: &'a str, version: &'a str },
}

impl Confirmation<'_> {
    pub(super) fn is_current(self, current_id: &str, status: Option<MatchStatus>) -> bool {
        match self {
            Self::Decline { id, status: rendered } | Self::End { id, status: rendered }
            | Self::Stop { id, status: rendered } => id == current_id && status == Some(rendered),
            Self::Photo { id, version } | Self::Preference { id, version } =>
                id == current_id && version == object_version(current_id),
        }
    }

    #[allow(dead_code)]
    pub(super) fn encode(self) -> String {
        let (action, id, version) = match self {
            Self::Decline { id, status } => ("d", id, status.as_str()),
            Self::End { id, status } => ("e", id, status.as_str()),
            Self::Stop { id, status } => ("s", id, status.as_str()),
            Self::Photo { id, version } => ("p", id, version),
            Self::Preference { id, version } => ("f", id, version),
        };
        let data = format!("cf:{action}:{id}:{version}");
        assert_eq!(Callback::parse(&data), Some(Callback::Confirm(self)), "invalid confirmation callback");
        data
    }
}

pub(super) fn object_version(id: &str) -> String {
    Sha256::digest(id.as_bytes())[..4].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn segment(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn hex(value: &str, size: usize) -> bool {
    value.len() == size && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn index(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_digit()) && value.parse::<usize>().is_ok()
}

fn language(value: &str) -> Option<Locale> {
    match value {
        "en" => Some(Locale::En),
        "fa" => Some(Locale::Fa),
        _ => None,
    }
}

fn edit(rest: &str) -> bool {
    let rest = rest.split_once(':').filter(|(revision, _)| hex(revision, 32)).map_or(rest, |(_, rest)| rest);
    match rest.split_once(':') {
        None => matches!(rest, "exit" | "finish" | "sections" | "back" | "next" | "skipsec" | "skip" | "na" | "done"),
        Some(("f", key)) => segment(key),
        Some(("sec" | "c" | "m", value)) => index(value),
        Some(("b" | "childmore", value)) => matches!(value, "0" | "1"),
        _ => false,
    }
}

impl<'a> Callback<'a> {
    pub(super) fn parse(data: &'a str) -> Option<Self> {
        if !(1..=64).contains(&data.len()) {
            return None;
        }
        let (verb, rest) = data.split_once(':')?;
        let parts = rest.split(':').collect::<Vec<_>>();
        Some(match (verb, parts.as_slice()) {
            ("chat" | "talk", [target]) if segment(target) => Self::Chat(target),
            ("claim", ["ok" | "edit"]) => Self::Claim(rest),
            ("consent", ["y" | "n"]) => Self::Consent(rest),
            ("edit", _) if edit(rest) => Self::Edit(rest),
            ("forget", ["y" | "n"]) => Self::Forget(rest),
            ("home", ["menu" | "profile" | "inbox" | "edit" | "prefs" | "photos" | "q" | "matches" | "chats" | "msg" | "lang" | "notify" | "delete" | "settings"]) => Self::Home(rest),
            ("pg", [list @ ("prefs" | "photos" | "q" | "matches" | "chats"), page]) if index(page) => Self::Page { list, page: page.parse().ok()? },
            ("intro", ["y" | "n", id]) if segment(id) => Self::Intro(rest),
            ("lang", [code]) => Self::Language(language(code)?),
            ("match", ["open", id]) if segment(id) => Self::MatchOpen(id),
            ("outcome", ["met" | "talking" | "no" | "done", id]) if segment(id) => Self::Outcome(rest),
            ("ph", ["del", id]) if segment(id) => Self::Photo(rest),
            ("pref", ["add" | "done"] | ["b", "0" | "1"] | ["s", "required" | "deal_breaker" | "preferred" | "flexible"]) => Self::Preference(rest),
            ("pref", ["del" | "f", id]) if segment(id) => Self::Preference(rest),
            ("pref", ["skip" | "cancel", "lo" | "hi", token]) if hex(token, 32) => Self::Preference(rest),
            ("undo", [token]) if hex(token, 32) => Self::Undo(token),
            ("pref", ["m", value]) if index(value) => Self::Preference(rest),
            ("q", ["start" | "pause", id]) if id.parse::<i64>().is_ok_and(|id| id > 0) => Self::Questionnaire(rest),
            ("q", ["a", id, item, value]) if id.parse::<i64>().is_ok_and(|id| id > 0) && index(item) && value.parse::<i32>().is_ok() => Self::Questionnaire(rest),
            ("reg", ["start" | "cancel"] | ["phone", "skip"] | ["consent" | "city", "y" | "n"] | ["likehome"] | ["photo", "done"] | ["date", "none"] | ["prov", "raw"]) => Self::Registration(rest),
            ("reg", ["date" | "prov", value]) if index(value) => Self::Registration(rest),
            ("reg", ["human", value]) if hex(value, 32) => Self::Registration(rest),
            ("reg", ["lang", code]) if language(code).is_some() => Self::Registration(rest),
            ("set", ["lang" | "unlink" | "forget"] | ["n", "on" | "off"]) => Self::Settings(rest),
            ("unlink", ["y" | "n"]) => Self::Unlink(rest),
            ("cf", [action, id, version]) if segment(id) => Self::Confirm(match *action {
                "d" => Confirmation::Decline { id, status: version.parse().ok()? },
                "e" => Confirmation::End { id, status: version.parse().ok()? },
                "s" => Confirmation::Stop { id, status: version.parse().ok()? },
                "p" if hex(version, 8) => Confirmation::Photo { id, version },
                "f" if hex(version, 8) => Confirmation::Preference { id, version },
                _ => return None,
            }),
            _ => return None,
        })
    }

    pub(super) fn safe_to_retry(self) -> bool {
        matches!(self, Self::Home(action) if action != "msg")
            || matches!(self, Self::MatchOpen(_) | Self::Language(_))
            || matches!(self, Self::Questionnaire(rest) if rest.starts_with("start:"))
    }
}
