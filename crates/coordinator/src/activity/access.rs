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
