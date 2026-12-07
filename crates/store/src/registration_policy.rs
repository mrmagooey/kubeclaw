//! The install-wide registration policy (one row, migration 0056) and the pure decision function over it.
//! Docs: `docs/specs/2026-10-27-v2-registration-policy.md` (R3, R4, R8, R18, R20).

use crate::audit::{insert_audit, scrub_audit_text};
use crate::identity::VerifiedOidcIdentity;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

pub const DEFAULT_PENDING_MAX: i32 = 1000;
pub const MAX_PENDING_MAX: i32 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegistrationMode {
    Open,
    Closed,
    Approval,
}

impl RegistrationMode {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Open, Self::Closed, Self::Approval];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Approval => "approval",
        }
    }

    /// Exact, case-sensitive: `"Closed"` is not a mode.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            "approval" => Some(Self::Approval),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationPolicy {
    pub mode: RegistrationMode,
    pub allowed_groups: Vec<String>,
    pub allowed_email_domains: Vec<String>,
    pub pending_max: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationPolicyRecord {
    pub policy: RegistrationPolicy,
    pub updated_at: DateTime<Utc>,
    pub updated_by: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    RegistrationClosed,
    GroupMismatch,
    DomainMismatch,
    EmailUnverified,
    PendingCap,
}

impl RefusalReason {
    /// The audit reason code (R15).
    pub fn code(self) -> &'static str {
        match self {
            Self::RegistrationClosed => "registration_closed",
            Self::GroupMismatch => "group_mismatch",
            Self::DomainMismatch => "domain_mismatch",
            Self::EmailUnverified => "email_unverified",
            Self::PendingCap => "pending_cap",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationDecision {
    Active,
    Pending,
    Refuse(RefusalReason),
}

/// The text after the LAST `@`, or `None` when there is no `@` or nothing after it.
fn email_domain(email: &str) -> Option<&str> {
    let (_, domain) = email.rsplit_once('@')?;
    if domain.is_empty() {
        None
    } else {
        Some(domain)
    }
}

/// Pure. The gate (R4, R8) first, in every mode, then the mode (R3). Groups are checked before domains so a
/// double mismatch reports `group_mismatch`. The pending CAP is not decided here: it needs the database (R10).
pub fn evaluate_registration(
    policy: &RegistrationPolicy,
    id: &VerifiedOidcIdentity,
) -> RegistrationDecision {
    use RegistrationDecision::{Active, Pending, Refuse};
    if !policy.allowed_groups.is_empty()
        && !id
            .groups
            .iter()
            .any(|g| policy.allowed_groups.contains(g))
    {
        return Refuse(RefusalReason::GroupMismatch);
    }
    if !policy.allowed_email_domains.is_empty() {
        if !id.email_verified {
            return Refuse(RefusalReason::EmailUnverified);
        }
        let Some(domain) = id.email.as_deref().and_then(email_domain) else {
            return Refuse(RefusalReason::DomainMismatch);
        };
        // ASCII-only lowering: `to_lowercase` would map U+212A KELVIN SIGN to `k` and let `cor\u{212A}.com` match `cork.com`.
        let domain = domain.to_ascii_lowercase();
        if !policy.allowed_email_domains.contains(&domain) {
            return Refuse(RefusalReason::DomainMismatch);
        }
    }
    match policy.mode {
        RegistrationMode::Open => Active,
        RegistrationMode::Closed => Refuse(RefusalReason::RegistrationClosed),
        RegistrationMode::Approval => Pending,
    }
}

/// Reads the single policy row. A missing row is an `Err` (callers refuse); there is no implicit default to `open`. An unknown mode string is also an `Err`, as defence in depth: unreachable while the DB CHECK exists, and not exercised by a test.
pub async fn get(db: impl sqlx::PgExecutor<'_>) -> anyhow::Result<RegistrationPolicyRecord> {
    type Row = (String, Vec<String>, Vec<String>, i32, DateTime<Utc>, Option<Uuid>);
    let (mode, allowed_groups, allowed_email_domains, pending_max, updated_at, updated_by): Row =
        sqlx::query_as(
            "SELECT mode, allowed_groups, allowed_email_domains, pending_max, updated_at, updated_by \
             FROM registration_policy WHERE id = 1",
        )
        .fetch_one(db)
        .await?;
    let mode = RegistrationMode::parse(&mode)
        .ok_or_else(|| anyhow::anyhow!("registration_policy.mode holds {mode:?}, which is not a known mode"))?;
    Ok(RegistrationPolicyRecord {
        policy: RegistrationPolicy { mode, allowed_groups, allowed_email_domains, pending_max },
        updated_at,
        updated_by,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyInvalid {
    pub field: &'static str,
    pub message: String,
}

const MAX_LIST: usize = 64;
const MAX_ENTRY_BYTES: usize = 253;

fn bad(field: &'static str, message: impl Into<String>) -> PolicyInvalid {
    PolicyInvalid { field, message: message.into() }
}

/// Validates and normalises a policy document (R19): exact lowercase `mode`; lists trimmed and de-duplicated (first
/// occurrence wins) BEFORE the 64-entry bound; each entry 1..=253 bytes; domains lowercased with `to_ascii_lowercase`,
/// ASCII only, only `[a-z0-9.-]`, no leading or trailing `.`; groups reject control characters; `pending_max` in
/// `1..=100000`. A wildcard such as `*.corp.com` is therefore refused.
pub fn normalize(
    mode: &str,
    groups: Vec<String>,
    domains: Vec<String>,
    pending_max: i64,
) -> Result<RegistrationPolicy, PolicyInvalid> {
    let mode = RegistrationMode::parse(mode)
        .ok_or_else(|| bad("mode", "mode must be one of open, closed, approval"))?;
    let pending_max = i32::try_from(pending_max)
        .ok()
        .filter(|n| (1..=MAX_PENDING_MAX).contains(n))
        .ok_or_else(|| bad("pending_max", format!("pending_max must be between 1 and {MAX_PENDING_MAX}")))?;

    fn clean(
        field: &'static str,
        raw: Vec<String>,
        entry: impl Fn(&str) -> Result<String, String>,
    ) -> Result<Vec<String>, PolicyInvalid> {
        let mut out: Vec<String> = Vec::new();
        for r in raw {
            let t = entry(r.trim()).map_err(|m| bad(field, m))?;
            if t.is_empty() || t.len() > MAX_ENTRY_BYTES {
                return Err(bad(field, format!("each entry must be 1 to {MAX_ENTRY_BYTES} bytes after trimming")));
            }
            if !out.contains(&t) {
                out.push(t);
                if out.len() > MAX_LIST {
                    return Err(bad(field, format!("at most {MAX_LIST} entries")));
                }
            }
        }
        Ok(out)
    }
    let allowed_groups = clean("allowed_groups", groups, |g| {
        if g.chars().any(char::is_control) {
            return Err("groups must not contain control characters".into());
        }
        Ok(g.to_string())
    })?;
    let allowed_email_domains = clean("allowed_email_domains", domains, |d| {
        if !d.is_ascii() {
            return Err("domains must be ASCII (use the punycode form)".into());
        }
        if d.contains('@') || d.starts_with('.') || d.ends_with('.') {
            return Err("a domain has no '@' and no leading or trailing '.'".into());
        }
        let d = d.to_ascii_lowercase();
        if !d.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-') {
            return Err("domains may contain only a-z, 0-9, '.' and '-'".into());
        }
        Ok(d)
    })?;
    Ok(RegistrationPolicy { mode, allowed_groups, allowed_email_domains, pending_max })
}

/// `mode=..;groups=a,b;domains=..;pending_max=..`, scrubbed and cut to 1000 chars: the audit reason of a PUT.
pub fn summary(p: &RegistrationPolicy) -> String {
    scrub_audit_text(
        &format!(
            "mode={};groups={};domains={};pending_max={}",
            p.mode.as_str(),
            p.allowed_groups.join(","),
            p.allowed_email_domains.join(","),
            p.pending_max
        ),
        1000,
    )
}

/// Replaces the whole document and writes the `admin:registration` audit row in the SAME transaction. Validation and
/// normalisation are the caller's job (`normalize`, Task 7); this writes what it is given. Errs when the row is missing.
pub async fn put(
    pool: &PgPool,
    policy: &RegistrationPolicy,
    actor: Uuid,
) -> anyhow::Result<RegistrationPolicyRecord> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "UPDATE registration_policy SET mode = $1, allowed_groups = $2, allowed_email_domains = $3, \
         pending_max = $4, updated_at = now(), updated_by = $5 WHERE id = 1",
    )
    .bind(policy.mode.as_str())
    .bind(&policy.allowed_groups)
    .bind(&policy.allowed_email_domains)
    .bind(policy.pending_max)
    .bind(actor)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    anyhow::ensure!(n == 1, "registration_policy row is missing");
    insert_audit(&mut *tx, actor, "admin", "admin:registration", "allow", &summary(policy), None).await?;
    let rec = get(&mut *tx).await?;
    tx.commit().await?;
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use RegistrationDecision::{Active, Pending, Refuse};
    use RegistrationMode::{Approval, Closed, Open};
    use RefusalReason::*;

    fn pol(mode: RegistrationMode, groups: &[&str], domains: &[&str]) -> RegistrationPolicy {
        RegistrationPolicy {
            mode,
            allowed_groups: groups.iter().map(|s| s.to_string()).collect(),
            allowed_email_domains: domains.iter().map(|s| s.to_string()).collect(),
            pending_max: 1000,
        }
    }

    fn ident(groups: &[&str], email: Option<&str>, verified: bool) -> VerifiedOidcIdentity {
        VerifiedOidcIdentity {
            issuer: "https://idp".into(),
            subject: "s".into(),
            email: email.map(str::to_string),
            groups: groups.iter().map(|s| s.to_string()).collect(),
            email_verified: verified,
        }
    }

    #[test]
    fn the_decision_matrix() {
        let rows: Vec<(&str, RegistrationPolicy, VerifiedOidcIdentity, RegistrationDecision)> = vec![
            ("open, no gate", pol(Open, &[], &[]), ident(&[], None, false), Active),
            ("closed, no gate", pol(Closed, &[], &[]), ident(&[], None, false), Refuse(RegistrationClosed)),
            ("approval, no gate", pol(Approval, &[], &[]), ident(&[], None, false), Pending),
            ("open + groups, none presented", pol(Open, &["admins"], &[]), ident(&[], None, false), Refuse(GroupMismatch)),
            ("closed + groups mismatch: the gate wins over the mode", pol(Closed, &["admins"], &[]), ident(&["staff"], None, false), Refuse(GroupMismatch)),
            ("approval + groups, one of several matches", pol(Approval, &["admins"], &[]), ident(&["staff", "admins"], None, false), Pending),
            ("groups are case-sensitive", pol(Open, &["Admins"], &[]), ident(&["admins"], None, false), Refuse(GroupMismatch)),
            ("domain match", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@corp.com"), true), Active),
            ("domain match is case-insensitive", pol(Open, &[], &["corp.com"]), ident(&[], Some("A@CORP.COM"), true), Active),
            ("unverified email, domain would match", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@corp.com"), false), Refuse(EmailUnverified)),
            ("verified but no email", pol(Open, &[], &["corp.com"]), ident(&[], None, true), Refuse(DomainMismatch)),
            ("other domain", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@evil.com"), true), Refuse(DomainMismatch)),
            ("the LAST @ decides: evil.com after a corp.com-looking prefix", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@corp.com@evil.com"), true), Refuse(DomainMismatch)),
            ("the LAST @ decides: corp.com after an evil.com-looking prefix", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@evil.com@corp.com"), true), Active),
            ("a trailing dot is a different domain", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@corp.com."), true), Refuse(DomainMismatch)),
            ("a subdomain is not the domain", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@mail.corp.com"), true), Refuse(DomainMismatch)),
            ("U+212A KELVIN SIGN must not lower to k", pol(Open, &[], &["cork.com"]), ident(&[], Some("a@cor\u{212A}.com"), true), Refuse(DomainMismatch)),
            ("nothing after the @", pol(Open, &[], &["corp.com"]), ident(&[], Some("a@"), true), Refuse(DomainMismatch)),
            ("both lists satisfied, approval", pol(Approval, &["staff"], &["corp.com"]), ident(&["staff"], Some("a@corp.com"), true), Pending),
            ("groups ok, domain wrong", pol(Open, &["staff"], &["corp.com"]), ident(&["staff"], Some("a@evil.com"), true), Refuse(DomainMismatch)),
            ("both wrong: groups are reported first", pol(Open, &["staff"], &["corp.com"]), ident(&[], Some("a@evil.com"), true), Refuse(GroupMismatch)),
            ("a mode never rescues a gate failure", pol(Approval, &[], &["corp.com"]), ident(&[], Some("a@evil.com"), true), Refuse(DomainMismatch)),
        ];
        for (name, policy, id, want) in rows {
            assert_eq!(evaluate_registration(&policy, &id), want, "{name}");
        }
    }

    #[test]
    fn mode_parse_is_exact() {
        for m in [Open, Closed, Approval] {
            assert_eq!(RegistrationMode::parse(m.as_str()), Some(m));
        }
        for bad in ["Closed", "OPEN", " open", "open ", "", "approve"] {
            assert_eq!(RegistrationMode::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn refusal_codes_are_the_audited_strings() {
        let got: Vec<&str> = [RegistrationClosed, GroupMismatch, DomainMismatch, EmailUnverified, PendingCap]
            .iter()
            .map(|r| r.code())
            .collect();
        assert_eq!(got, ["registration_closed", "group_mismatch", "domain_mismatch", "email_unverified", "pending_cap"]);
    }

    #[test]
    fn summary_scrubs_control_characters_and_is_bounded() {
        let p = pol(Open, &["a\nb"], &[]);
        assert_eq!(summary(&p), "mode=open;groups=a_b;domains=;pending_max=1000");
        let long = pol(Open, &[&"g".repeat(5000)], &[]);
        assert_eq!(summary(&long).chars().count(), 1000);
    }

    fn n(mode: &str, g: &[&str], d: &[&str], max: i64) -> Result<RegistrationPolicy, PolicyInvalid> {
        normalize(mode, g.iter().map(|s| s.to_string()).collect(), d.iter().map(|s| s.to_string()).collect(), max)
    }

    #[test]
    fn normalize_trims_lowercases_domains_and_deduplicates_preserving_first_seen_order() {
        let p = n("approval", &[" staff ", "ops", "staff", "ops "], &["Corp.COM", " corp.com", "b.example"], 50).unwrap();
        assert_eq!(p.allowed_groups, ["staff", "ops"], "groups keep case; only whitespace is trimmed");
        assert_eq!(p.allowed_email_domains, ["corp.com", "b.example"]);
        assert_eq!((p.mode, p.pending_max), (RegistrationMode::Approval, 50));
    }

    #[test]
    fn normalize_rejects_each_invalid_field_with_its_field_name() {
        let cases: Vec<(&str, Result<RegistrationPolicy, PolicyInvalid>)> = vec![
            ("mode", n("Closed", &[], &[], 10)),
            ("mode", n("", &[], &[], 10)),
            ("allowed_groups", n("open", &[""], &[], 10)),
            ("allowed_groups", n("open", &["   "], &[], 10)),
            ("allowed_groups", n("open", &[&"g".repeat(254)], &[], 10)),
            ("allowed_email_domains", n("open", &[], &["a@corp.com"], 10)),
            ("allowed_email_domains", n("open", &[], &[".corp.com"], 10)),
            ("allowed_email_domains", n("open", &[], &["corp.com."], 10)),
            ("allowed_email_domains", n("open", &[], &["c\u{f6}rp.com"], 10)),
            ("allowed_email_domains", n("open", &[], &[""], 10)),
            ("allowed_email_domains", n("open", &[], &[&"d".repeat(254)], 10)),
            ("allowed_email_domains", n("open", &[], &["*.corp.com"], 10)),
            ("allowed_email_domains", n("open", &[], &["cor p.com"], 10)),
            ("allowed_email_domains", n("open", &[], &["corp.com/x"], 10)),
            ("allowed_groups", n("open", &["a\nb"], &[], 10)),
            ("allowed_groups", n("open", &["a\u{0}b"], &[], 10)),
            ("pending_max", n("open", &[], &[], 0)),
            ("pending_max", n("open", &[], &[], 100_001)),
            ("pending_max", n("open", &[], &[], -5)),
        ];
        for (field, r) in cases {
            assert_eq!(r.expect_err(field).field, field);
        }
        assert!(n("open", &[], &[], 100_000).is_ok());
        assert!(n("open", &[], &[], 1).is_ok());
    }

    #[test]
    fn normalize_bounds_each_list_at_64_distinct_entries() {
        let many: Vec<String> = (0..64).map(|i| format!("g{i}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(n("open", &refs, &[], 10).is_ok(), "64 is allowed");
        let mut over = many.clone();
        over.push("g64".into());
        let refs: Vec<&str> = over.iter().map(String::as_str).collect();
        assert_eq!(n("open", &refs, &[], 10).unwrap_err().field, "allowed_groups");
        // duplicates collapse BEFORE the bound: 100 copies of one group are one entry
        let dup = vec!["same"; 100];
        assert!(n("open", &dup, &[], 10).is_ok());
    }
}

#[cfg(test)]
mod all_lists_registrationmode {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `RegistrationMode::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: RegistrationMode) -> usize {
        match v {
            RegistrationMode::Open => 0,
            RegistrationMode::Closed => 1,
            RegistrationMode::Approval => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = RegistrationMode::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}
