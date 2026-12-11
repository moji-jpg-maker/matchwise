//! Who may use the staff bot, and what they may reach. The directory is swapped in place on reload, so a member
//! added or removed by editing the configuration takes effect without a restart.

use std::collections::BTreeMap;

/// A staff role. `owner` runs the operation; `matchmaker` works with people.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Owner,
    Matchmaker,
}

impl Role {
    pub fn parse(raw: &str) -> Result<Role, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" => Ok(Role::Owner),
            "matchmaker" => Ok(Role::Matchmaker),
            other => Err(format!("[staff.members].role {other:?} is not one of owner, matchmaker")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Matchmaker => "matchmaker",
        }
    }
}

/// The screens the staff bot can open. The role decides which are reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Profiles,
    Intake,
    Matches,
    Inbox,
    Agent,
    Settings,
    Ops,
}

impl Area {
    pub fn parse(raw: &str) -> Option<Area> {
        match raw {
            "profiles" => Some(Area::Profiles),
            "intake" => Some(Area::Intake),
            "matches" => Some(Area::Matches),
            "inbox" => Some(Area::Inbox),
            "agent" => Some(Area::Agent),
            "settings" => Some(Area::Settings),
            "ops" => Some(Area::Ops),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Area::Profiles => "profiles",
            Area::Intake => "intake",
            Area::Matches => "matches",
            Area::Inbox => "inbox",
            Area::Agent => "agent",
            Area::Settings => "settings",
            Area::Ops => "ops",
        }
    }

    /// The owner-only areas.
    pub fn owners_only(self) -> bool {
        matches!(self, Area::Settings | Area::Ops)
    }

    /// Built areas are reachable; the rest show "coming soon" in phase 1.
    pub fn built(self) -> bool {
        matches!(self, Area::Ops | Area::Intake | Area::Profiles | Area::Matches | Area::Inbox | Area::Agent | Area::Settings)
    }
}

/// Whether `role` can reach `area`.
pub fn can(role: Role, area: Area) -> bool {
    match role {
        Role::Owner => true,
        Role::Matchmaker => !area.owners_only(),
    }
}

/// One configured member. The name is for the operator's own reading and is never logged or audited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub chat_id: i64,
    pub role: Role,
    pub name: Option<String>,
}

/// The set of allowed staff chats, keyed by chat id.
#[derive(Debug, Clone, Default)]
pub struct StaffDirectory {
    by_chat: BTreeMap<i64, Member>,
}

impl StaffDirectory {
    pub fn new(members: Vec<Member>) -> Self {
        let mut dir = Self::default();
        for member in members {
            dir.by_chat.insert(member.chat_id, member);
        }
        dir
    }

    pub fn role_of(&self, chat_id: i64) -> Option<Role> {
        self.by_chat.get(&chat_id).map(|m| m.role)
    }

    pub fn member(&self, chat_id: i64) -> Option<&Member> {
        self.by_chat.get(&chat_id)
    }

    pub fn owners(&self) -> Vec<i64> {
        self.by_chat.values().filter(|m| m.role == Role::Owner).map(|m| m.chat_id).collect()
    }

    pub fn has_owner(&self) -> bool {
        self.by_chat.values().any(|m| m.role == Role::Owner)
    }

    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.by_chat.values()
    }

    pub fn len(&self) -> usize {
        self.by_chat.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_reach_everything_and_matchmakers_do_not() {
        for area in [Area::Profiles, Area::Intake, Area::Matches, Area::Inbox, Area::Agent, Area::Settings, Area::Ops] {
            assert!(can(Role::Owner, area), "{area:?}");
        }
        assert!(can(Role::Matchmaker, Area::Profiles));
        assert!(can(Role::Matchmaker, Area::Agent));
        assert!(!can(Role::Matchmaker, Area::Settings));
        assert!(!can(Role::Matchmaker, Area::Ops));
    }

    #[test]
    fn the_directory_finds_roles() {
        let dir = StaffDirectory::new(vec![
            Member { chat_id: 1, role: Role::Owner, name: Some("Boss".into()) },
            Member { chat_id: 2, role: Role::Matchmaker, name: None },
        ]);
        assert_eq!(dir.role_of(1), Some(Role::Owner));
        assert_eq!(dir.role_of(2), Some(Role::Matchmaker));
        assert_eq!(dir.role_of(3), None);
        assert_eq!(dir.owners(), vec![1]);
        assert!(dir.has_owner());
    }

    #[test]
    fn roles_parse_and_reject_unknown() {
        assert_eq!(Role::parse("Owner"), Ok(Role::Owner));
        assert_eq!(Role::parse("matchmaker"), Ok(Role::Matchmaker));
        assert!(Role::parse("admin").is_err());
    }
}
