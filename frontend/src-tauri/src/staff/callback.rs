use super::engine::MAX_CALLBACK_BYTES;

#[derive(Clone, Copy)]
pub(super) enum Route {
    Navigation,
    Operations,
    Intake,
    Profiles,
    Matches,
    Inbox,
    Agent,
    Settings,
    Export,
    Jobs,
    Questionnaires,
}

pub(super) struct Callback<'a> {
    pub route: Route,
    parts: Vec<&'a str>,
}

impl<'a> Callback<'a> {
    pub fn parse(data: &'a str) -> Option<Self> {
        if data.len() > MAX_CALLBACK_BYTES { return None; }
        let parts: Vec<_> = data.split(':').collect();
        if parts.iter().any(|part| part.is_empty() || part.chars().any(char::is_whitespace)) {
            return None;
        }
        let route = match parts.as_slice() {
            ["home", "back"] | ["home", "open", _] | ["lang", "set", "en" | "fa"] | ["flow", "cancel"] => Route::Navigation,
            ["ops", "status" | "pause" | "resume" | "spend" | "digest" | "reload" | "doctor"] | ["ops", "veto", _] => Route::Operations,
            ["in", "rr" | "bcx" | "brs" | "brt", _] | ["intake", "retry" | "dups" | "leftover"]
            | ["it", "add", _] | ["intake", "dup", _, _] | ["sug", _, _] => Route::Intake,
            ["pr", "open" | "rev" | "edit" | "ef" | "act" | "arc" | "del" | "delok" | "ph" | "pha" | "phx" |
                   "phd" | "pref" | "prefd" | "link" | "unlink" | "inv" | "undo" | "undoa" | "note" | "pv" | "sugv" | "suge", _]
            | ["pf", _] => Route::Profiles,
            ["pr", "find", page] | ["pr", "find" | "ph" | "pref", _, page]
                if page.parse::<usize>().is_ok() => Route::Profiles,
            ["mt", "list" | "open" | "pf" | "t" | "r" | "o" | "h" | "hr" | "hd" | "hu" | "n" | "rs" | "u" | "ip" | "ap" | "aa", _]
            | ["fm", "start", _] | ["fm", "rs", _, _] => Route::Matches,
            ["mt", "page" | "pf", _, page] | ["fm", "p" | "s" | "c", _, page]
                if page.parse::<usize>().is_ok() => Route::Matches,
            ["ib", "home" | "id" | "fail" | "m" | "r" | "i" | "d" | "pc"]
            | ["ib", "id" | "t" | "rep" | "ri" | "rif" | "res" | "dr" | "drd" | "drok" | "ci" | "o", _]
            | ["ib", "ir", _, "n" | "c"] | ["ib", "ir", _, "l", _]
            | ["pc", "a" | "b" | "e" | "t", _] => Route::Inbox,
            ["ib", "ri", _, page] if page.parse::<usize>().is_ok() => Route::Inbox,
            ["ag", "props" | "pause" | "resume" | "lvl" | "bud"]
            | ["ag", "run" | "pa" | "pr" | "veto" | "runnow" | "undoall" | "setlvl" | "bud", _] => Route::Agent,
            ["ag", "runs" | "sched", page] if page.parse::<usize>().is_ok() => Route::Agent,
            ["st", _, ..] | ["cf", "ok" | "no"] => Route::Settings,
            ["ex", "warn" | "cancel"] | ["ex", "pick" | "ok" | "send", "outcomes" | "exposure" | "readiness"] => Route::Export,
            ["jb", "c" | "r" | "s", id] if id.parse::<i64>().is_ok_and(|id| id > 0) => Route::Jobs,
            ["qn", "a" | "as" | "r" | "s", _] => Route::Questionnaires,
            ["qn", "as" | "r", _, page] if page.parse::<usize>().is_ok() => Route::Questionnaires,
            _ => return None,
        };
        Some(Self { route, parts })
    }

    pub fn parts(&self) -> &[&'a str] { &self.parts }
}
