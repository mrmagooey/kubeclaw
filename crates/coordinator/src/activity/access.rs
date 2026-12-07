//! Who may see which activity entry, and at what level (docs/specs/2026-11-27-v2-activity.md section 6.1).

use std::collections::HashSet;

use async_trait::async_trait;
use kubeclaw_store::PrincipalId;
use uuid::Uuid;

use super::EntryMeta;

/// The level a reader sees an entry at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Status,
    Detail,
}

impl Level {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Status, Self::Detail];

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Status => "status",
            Level::Detail => "detail",
        }
    }
}

/// A reader principal with the facts a level decision needs, loaded by the route per request (and per keepalive).
#[derive(Debug, Clone)]
pub struct Reader {
    pub principal: PrincipalId,
    /// Holds Read on `admin:turns` (`effective_grants`, no audit).
    pub admin: bool,
    /// Conversations the principal is a roster member of (`MemberSource`).
    pub members: HashSet<Uuid>,
}

impl Reader {
    pub fn is_owner(&self, m: &EntryMeta) -> bool {
        self.principal == m.owner
    }
}

/// The level at which `r` sees `m`, `None` when the entry does not exist for `r`. Evaluated on every read: owner first, then
/// admin, then roster member.
pub fn level_for(r: &Reader, m: &EntryMeta) -> Option<Level> {
    let owner_or_admin = if m.detail_allowed {
        Level::Detail
    } else {
        Level::Status
    };
    if r.principal == m.owner || r.admin {
        return Some(owner_or_admin);
    }
    if m.members_allowed && r.members.contains(&m.conversation_id) {
        return Some(Level::Status);
    }
    None
}

/// Who is reading, as far as the hub is concerned: the level at which an entry is visible and whether the reader owns it. [`Reader`]
/// (an owner, an admin, a roster member) and [`DelegatedReader`] (a grant holder) are the two.
pub trait Viewer {
    fn level_of(&self, m: &EntryMeta) -> Option<Level>;
    fn owns(&self, m: &EntryMeta) -> bool;
}

impl Viewer for Reader {
    fn level_of(&self, m: &EntryMeta) -> Option<Level> {
        level_for(self, m)
    }

    fn owns(&self, m: &EntryMeta) -> bool {
        self.is_owner(m)
    }
}

/// A delegate reading through `/v1/delegated/activity/turns` and `/v1/delegated/activity/events` (docs/specs/2026-12-05-v2-delegated-access.md D4, D6): it sees the entries owned
/// by the targets of its `activity` grants, at the status level only. The caller's own entries, roster and operator rights do not count
/// here: on these routes the caller acts as a delegate.
#[derive(Debug, Clone)]
pub struct DelegatedReader {
    pub principal: PrincipalId,
    /// The users the caller holds an active grant covering `activity` on.
    pub owners: HashSet<Uuid>,
}

/// The level at which a delegate sees `m`: `Status` for an entry of a target, `None` for anything else (never `Detail`, whatever the
/// instance allows).
pub fn delegated_level(r: &DelegatedReader, m: &EntryMeta) -> Option<Level> {
    (m.owner != r.principal && r.owners.contains(&m.owner.0)).then_some(Level::Status)
}

impl Viewer for DelegatedReader {
    fn level_of(&self, m: &EntryMeta) -> Option<Level> {
        delegated_level(self, m)
    }

    /// A delegate never owns an entry it reads: `approval_id` stays owner-only.
    fn owns(&self, _m: &EntryMeta) -> bool {
        false
    }
}

/// The conversations a principal is a roster member of (spec 6.1). A failing source means an empty set for the caller (fail closed).
#[async_trait]
pub trait MemberSource: Send + Sync {
    async fn members_of(&self, principal: PrincipalId) -> anyhow::Result<HashSet<Uuid>>;
}

/// The cycle 1 source: nobody is a member of anything.
pub struct NoMembers;

#[async_trait]
impl MemberSource for NoMembers {
    async fn members_of(&self, _principal: PrincipalId) -> anyhow::Result<HashSet<Uuid>> {
        Ok(HashSet::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::test_meta;

    fn reader(p: u128, admin: bool, members: &[Uuid]) -> Reader {
        Reader {
            principal: PrincipalId(Uuid::from_u128(p)),
            admin,
            members: members.iter().copied().collect(),
        }
    }

    #[test]
    fn level_table() {
        let conv = Uuid::from_u128(77);
        let owner = PrincipalId(Uuid::from_u128(1));
        let meta = |detail, members| test_meta("t", owner, conv, detail, members);
        // owner
        assert_eq!(
            level_for(&reader(1, false, &[]), &meta(true, false)),
            Some(Level::Detail)
        );
        assert_eq!(
            level_for(&reader(1, false, &[]), &meta(false, false)),
            Some(Level::Status)
        );
        // admin who is not the owner
        assert_eq!(
            level_for(&reader(2, true, &[]), &meta(true, false)),
            Some(Level::Detail)
        );
        assert_eq!(
            level_for(&reader(2, true, &[]), &meta(false, false)),
            Some(Level::Status)
        );
        // member
        assert_eq!(
            level_for(&reader(3, false, &[conv]), &meta(true, true)),
            Some(Level::Status),
            "never detail"
        );
        assert_eq!(
            level_for(&reader(3, false, &[conv]), &meta(true, false)),
            None,
            "members_allowed off"
        );
        assert_eq!(
            level_for(&reader(3, false, &[Uuid::from_u128(1)]), &meta(true, true)),
            None,
            "other conversation"
        );
        // stranger
        assert_eq!(level_for(&reader(4, false, &[]), &meta(true, true)), None);
        // owner who is also a member: the owner rule wins
        assert_eq!(
            level_for(&reader(1, false, &[conv]), &meta(true, true)),
            Some(Level::Detail)
        );
    }

    #[test]
    fn level_does_not_depend_on_approval_id() {
        // `approval_id` is a projection concern (owner only), not a level: an admin who is not the owner has the same level.
        let owner = PrincipalId(Uuid::from_u128(1));
        let m = test_meta("t", owner, Uuid::nil(), true, false);
        assert_eq!(
            level_for(&reader(1, false, &[]), &m),
            level_for(&reader(2, true, &[]), &m)
        );
        assert!(reader(1, false, &[]).is_owner(&m));
        assert!(!reader(2, true, &[]).is_owner(&m));
    }

    fn delegate(p: u128, owners: &[u128]) -> DelegatedReader {
        DelegatedReader {
            principal: PrincipalId(Uuid::from_u128(p)),
            owners: owners.iter().map(|o| Uuid::from_u128(*o)).collect(),
        }
    }

    #[test]
    fn delegated_level_table() {
        let owner = PrincipalId(Uuid::from_u128(1));
        let meta = |detail, members| test_meta("t", owner, Uuid::from_u128(77), detail, members);
        // a delegate of the owner: status, even when the instance allows detail
        assert_eq!(
            delegated_level(&delegate(5, &[1]), &meta(true, false)),
            Some(Level::Status)
        );
        assert_eq!(
            delegated_level(&delegate(5, &[1]), &meta(false, true)),
            Some(Level::Status)
        );
        // not a delegate of the owner (another target, none)
        assert_eq!(delegated_level(&delegate(5, &[2]), &meta(true, true)), None);
        assert_eq!(delegated_level(&delegate(5, &[]), &meta(true, true)), None);
        // the caller's own entries are not a delegated view
        assert_eq!(
            delegated_level(&delegate(1, &[1]), &meta(true, false)),
            None
        );
    }

    #[test]
    fn a_delegate_never_owns_an_entry_so_never_sees_the_approval_id() {
        let owner = PrincipalId(Uuid::from_u128(1));
        let m = test_meta("t", owner, Uuid::nil(), true, false);
        let d = delegate(5, &[1]);
        assert!(!d.owns(&m));
        // even a delegate that is also an operator reads at status through this viewer: the viewer has no admin notion.
        assert_eq!(d.level_of(&m), Some(Level::Status));
        assert!(
            reader(1, false, &[]).owns(&m),
            "the Reader impl keeps the owner rule"
        );
    }

    #[tokio::test]
    async fn no_members_is_empty() {
        assert!(NoMembers
            .members_of(PrincipalId(Uuid::from_u128(1)))
            .await
            .unwrap()
            .is_empty());
    }

    struct Failing;

    #[async_trait]
    impl MemberSource for Failing {
        async fn members_of(&self, _p: PrincipalId) -> anyhow::Result<HashSet<Uuid>> {
            anyhow::bail!("roster unavailable")
        }
    }

    #[tokio::test]
    async fn a_failing_member_source_reports_the_error_and_the_caller_falls_back_to_empty() {
        let src: &dyn MemberSource = &Failing;
        let members = src
            .members_of(PrincipalId(Uuid::from_u128(1)))
            .await
            .unwrap_or_default();
        assert!(members.is_empty());
        let r = Reader {
            principal: PrincipalId(Uuid::from_u128(3)),
            admin: false,
            members,
        };
        let m = test_meta(
            "t",
            PrincipalId(Uuid::from_u128(1)),
            Uuid::from_u128(5),
            true,
            true,
        );
        assert_eq!(level_for(&r, &m), None, "fail closed");
    }
}

#[cfg(test)]
mod all_lists_level {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `Level::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Level) -> usize {
        match v {
            Level::Status => 0,
            Level::Detail => 1,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = Level::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..2).collect::<Vec<_>>());
    }
}
