//! G6b: external credentials for externally-deployed capabilities
//! (docs/specs/2026-10-08-v2-capability-credentials.md). The exchange mints a broker token naming the manifest's
//! declared credentials that the service principal is granted AND that are usable catalog entries. This module holds
//! the pure planning, the authorizer loop and the audit grammar; `exchange.rs` calls them.

use kubeclaw_broker::token::SvcDescriptor;
use kubeclaw_broker::{Catalog, Destination};
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, Verb};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;

use crate::secrets::resolve::{shared_service_for_capability, SharedLookup};

/// A capability manifest may declare at most this many credentials (the JSON schema's `maxItems`, enforced again at
/// exchange time because stored manifests are never re-validated, R216). It bounds the per-exchange authz audit rows.
pub const CREDENTIAL_CAP: usize = 16;

/// The audit `reason` of the exchange's single success row is cut to this many bytes (SD6).
pub const AUDIT_REASON_MAX: usize = 512;
/// The id an over-cap list is reported under (`exchanged;withheld=*:over_cap`, SD5): the list is unbounded and
/// operator-authored, so its ids are not listed.
pub const OVER_CAP_ID: &str = "*";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldReason {
    NotGranted,
    NotInCatalog,
    ModeNotUsable,
    OverCap,
    /// An operator service the capability cannot use: a per-user template, not `active`, or without a usable key.
    ServiceNotUsable,
}

impl WithheldReason {
    pub fn as_str(self) -> &'static str {
        match self {
            WithheldReason::NotGranted => "not_granted",
            WithheldReason::NotInCatalog => "not_in_catalog",
            WithheldReason::ModeNotUsable => "mode_not_usable",
            WithheldReason::OverCap => "over_cap",
            WithheldReason::ServiceNotUsable => "service_not_usable",
        }
    }
}

/// What the coordinator's catalog view says about one id (spec §5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogClass {
    Absent,
    Unusable,
    Usable,
}

/// Mirrors `jobs::credential_ids` (a tool Job's second gate) but WITHHOLDS instead of failing: the exchange must keep
/// delivering the delegation. Independent code on purpose (the same duplicated-gate reasoning as `credential_ids`).
pub fn classify(catalog: &Catalog, id: &str) -> CatalogClass {
    match catalog.entries.iter().find(|e| e.id == id) {
        None => CatalogClass::Absent,
        Some(entry) => match entry.destination {
            Destination::Tunnel { .. } | Destination::Verify { .. } => CatalogClass::Unusable,
            Destination::Host { .. }
            | Destination::Range { .. }
            | Destination::Public { .. }
            | Destination::Tcp { .. } => CatalogClass::Usable,
        },
    }
}

/// The pure half of the effective set: ids that may be asked about, and ids already withheld.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    /// Sorted, deduped, at most `CREDENTIAL_CAP`, all usable catalog entries.
    pub candidates: Vec<String>,
    pub withheld: Vec<(String, WithheldReason)>,
}

/// Cap, sort, dedupe, catalog filter (SD2: the cap is checked FIRST, on DISTINCT ids, and an over-cap list never
/// reaches `classify`). Ids that cannot be minted never reach the authorizer, so they cost no authz audit row.
pub fn plan_with(manifest_ids: &[String], classify: impl Fn(&str) -> CatalogClass) -> Plan {
    let mut ids: Vec<String> = manifest_ids.to_vec();
    ids.sort();
    ids.dedup();
    if ids.len() > CREDENTIAL_CAP {
        return Plan {
            candidates: Vec::new(),
            withheld: vec![(OVER_CAP_ID.to_string(), WithheldReason::OverCap)],
        };
    }
    let mut plan = Plan::default();
    for id in ids {
        match classify(&id) {
            CatalogClass::Absent => plan.withheld.push((id, WithheldReason::NotInCatalog)),
            CatalogClass::Unusable => plan.withheld.push((id, WithheldReason::ModeNotUsable)),
            CatalogClass::Usable => plan.candidates.push(id),
        }
    }
    plan
}

pub fn plan_credentials(manifest_ids: &[String], catalog: &Catalog) -> Plan {
    plan_with(manifest_ids, |id| classify(catalog, id))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Effective {
    /// Sorted, deduped, at most `CREDENTIAL_CAP`; a broker token is minted exactly when this is non-empty.
    pub creds: Vec<String>,
    /// Sorted by id.
    pub withheld: Vec<(String, WithheldReason)>,
    /// Operator `shared` services granted to this capability, as signed descriptors (spec 5.1, G6b shared only).
    pub services: Vec<NamedService>,
}

/// A granted operator service: the manifest name and the descriptor the broker token carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedService {
    pub name: String,
    pub descriptor: SvcDescriptor,
}

fn request(principal: PrincipalId, capability: &str, id: &str) -> AuthzRequest {
    AuthzRequest {
        principal,
        verb: Verb::Invoke,
        resource: ResourceRef(format!("credential:{id}")),
        channel: None,
        via: Some(format!("capability:{capability}")),
        rationale: None,
        agent_run: None,
    }
}

/// One authorizer call per candidate, in order. An `Err` fails the WHOLE step (no partial `Effective`): a failed
/// measurement is neither "granted" nor "not granted" (SD10). `channel: None` is service mode: the decision is the
/// principal's own effective grants; `turn/tools.rs authorize_credential` is not reused (it needs a `TurnContext`).
pub async fn grant_credentials(
    policy: &dyn PolicyEngine,
    principal: PrincipalId,
    capability: &str,
    plan: Plan,
) -> anyhow::Result<Effective> {
    let mut creds = Vec::new();
    let mut withheld = plan.withheld;
    for id in plan.candidates {
        let decision = policy
            .authorize(&request(principal, capability, &id))
            .await?;
        match decision {
            Decision::Allow => creds.push(id),
            Decision::Deny { .. } => withheld.push((id, WithheldReason::NotGranted)),
        }
    }
    withheld.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Effective {
        creds,
        withheld,
        services: Vec::new(),
    })
}

/// `plan_credentials`, then: an id the static catalog does not know may name an OPERATOR service. A `shared`, `active`, keyed one
/// becomes a candidate (authorized below like any credential); a template, an inactive one or one without a usable key stays
/// withheld as `service_not_usable`; an id that names nothing stays `not_in_catalog`. A store failure is an `Err` (the exchange fails
/// closed).
pub async fn plan_with_services(
    pool: &PgPool,
    manifest_ids: &[String],
    catalog: &Catalog,
) -> anyhow::Result<(Plan, Vec<NamedService>)> {
    let mut plan = plan_credentials(manifest_ids, catalog);
    let mut services = Vec::new();
    let withheld = std::mem::take(&mut plan.withheld);
    for (id, reason) in withheld {
        if reason != WithheldReason::NotInCatalog || id == OVER_CAP_ID {
            plan.withheld.push((id, reason));
            continue;
        }
        match shared_service_for_capability(pool, &id).await? {
            SharedLookup::NotAService => plan.withheld.push((id, WithheldReason::NotInCatalog)),
            SharedLookup::NotUsable => plan.withheld.push((id, WithheldReason::ServiceNotUsable)),
            SharedLookup::Usable(descriptor) => services.push(NamedService {
                name: id,
                descriptor,
            }),
        }
    }
    Ok((plan, services))
}

/// `grant_credentials` for the static candidates AND the service candidates (same `credential:<id>` resource, same `via`): one
/// authorizer call and one engine audit row per candidate. A service the principal is not granted is withheld `not_granted`.
pub async fn effective_with_services(
    policy: &dyn PolicyEngine,
    principal: PrincipalId,
    capability: &str,
    plan: Plan,
    services: Vec<NamedService>,
) -> anyhow::Result<Effective> {
    let mut effective = grant_credentials(policy, principal, capability, plan).await?;
    if services.is_empty() {
        return Ok(effective);
    }
    let names: Vec<String> = services.iter().map(|s| s.name.clone()).collect();
    let granted = grant_credentials(
        policy,
        principal,
        capability,
        Plan {
            candidates: names,
            withheld: Vec::new(),
        },
    )
    .await?;
    effective.services = services
        .into_iter()
        .filter(|s| granted.creds.contains(&s.name))
        .collect();
    effective.withheld.extend(granted.withheld);
    effective.withheld.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(effective)
}

/// An id is catalog-authored, but a stored manifest can hold anything: a grammar character, a control character or the
/// empty string would corrupt the one audit row, so it is rendered `?` (and logged at debug, Debug-escaped).
fn audit_id(id: &str) -> String {
    if id.is_empty()
        || id
            .chars()
            .any(|c| matches!(c, ';' | ',' | ':' | '=') || c.is_control())
    {
        tracing::debug!(id = ?id, "a credential id carries a character outside the audit grammar; audited as '?'"); // debug, not warn: a stored manifest is unbounded and this runs on every exchange
        "?".to_string()
    } else {
        id.to_string()
    }
}

/// `items` joined by `,`, cut at the last whole item so the result fits `budget` bytes; dropped items are reported as
/// `,+N` (`+N` when no whole item fits). The bool says whether anything was cut.
fn fit(items: &[String], budget: usize) -> (String, bool) {
    for kept in (0..=items.len()).rev() {
        let dropped = items.len() - kept;
        let mut s = items[..kept].join(",");
        if dropped > 0 {
            if kept > 0 {
                s.push(',');
            }
            s.push_str(&format!("+{dropped}"));
        }
        if s.len() <= budget {
            return (s, dropped > 0);
        }
    }
    // Unreachable in practice: `kept == 0` yields `+N` (a few bytes) against a budget of hundreds, or "" for no items.
    // An empty string with `cut = true` is the conservative answer (nothing claimed, truncation flagged), never a
    // plausible-looking list.
    (String::new(), true)
}

/// The `reason` of the exchange's ONE success audit row (spec §9):
/// `exchanged[;creds=a,b][;withheld=x:not_granted,...]`, at most `AUDIT_REASON_MAX` bytes. If the `creds=` list itself
/// had to be cut, the `withheld=` part is omitted (the row is already at the cap; the engine's per-credential rows
/// carry the detail).
pub fn success_reason(effective: &Effective) -> String {
    let mut creds = effective.creds.clone();
    creds.extend(effective.services.iter().map(|s| s.name.clone()));
    creds.sort();
    let mut withheld = effective.withheld.clone();
    withheld.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from("exchanged");
    let mut creds_cut = false;
    if !creds.is_empty() {
        let items: Vec<String> = creds.iter().map(|c| audit_id(c)).collect();
        let prefix = ";creds=";
        let budget = AUDIT_REASON_MAX.saturating_sub(out.len() + prefix.len());
        let (body, cut) = fit(&items, budget);
        out.push_str(prefix);
        out.push_str(&body);
        creds_cut = cut;
    }
    if !withheld.is_empty() && !creds_cut {
        let items: Vec<String> = withheld
            .iter()
            .map(|(id, reason)| format!("{}:{}", audit_id(id), reason.as_str()))
            .collect();
        let prefix = ";withheld=";
        let budget = AUDIT_REASON_MAX.saturating_sub(out.len() + prefix.len());
        let (body, _) = fit(&items, budget);
        out.push_str(prefix);
        out.push_str(&body);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{credential_ids, ToolManifestRow};
    use kubeclaw_broker::{CatalogEntry, CredentialPosition, SecretRef};
    use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, Verb};
    use kubeclaw_proto::{validate, SchemaKind};
    use serde_json::json;
    use std::sync::Mutex;
    use WithheldReason::*;

    fn entry(id: &str, destination: Destination) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination,
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".into(),
                name: "broker-credentials".into(),
                key: "k".into(),
            }),
        }
    }

    /// h = Host, r = Range, t = Tunnel, v = Verify.
    fn catalog() -> Catalog {
        Catalog {
            entries: vec![
                entry(
                    "h",
                    Destination::Host {
                        host: "api.example.com".into(),
                        port: 443,
                    },
                ),
                entry(
                    "r",
                    Destination::Range {
                        cidr: "192.168.58.0/24".into(),
                        ports: vec![18080],
                    },
                ),
                entry(
                    "t",
                    Destination::Tunnel {
                        tunnel_host: "tcp-echo".into(),
                        tunnel_port: 9000,
                    },
                ),
                entry(
                    "v",
                    Destination::Verify {
                        algorithm: "hmac_sha256".into(),
                    },
                ),
            ],
        }
    }

    fn public_entry(id: &str) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Public {
                public: kubeclaw_broker::PublicPolicy {
                    hosts: vec!["example.org".into()],
                    any_public: false,
                    ports: vec![443],
                    allow_private_cidrs: vec![],
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    #[test]
    fn a_tcp_entry_is_usable_by_a_capability_token() {
        let catalog = Catalog::from_json(&serde_json::json!({"entries":[
            {"id":"db-tcp","tcp":{"hosts":["db.corp.test"],"ports":[5432]}}
        ]}))
        .unwrap();
        assert_eq!(classify(&catalog, "db-tcp"), CatalogClass::Usable);
        assert_eq!(classify(&catalog, "nope"), CatalogClass::Absent);
    }

    #[test]
    fn classify_a_public_entry_is_usable_and_the_other_kinds_keep_their_class() {
        let mut c = catalog();
        c.entries.push(public_entry("p"));
        assert_eq!(
            classify(&c, "p"),
            CatalogClass::Usable,
            "the exchange may mint a broker token naming a public entry"
        );
        assert_eq!(classify(&c, "h"), CatalogClass::Usable);
        assert_eq!(classify(&c, "r"), CatalogClass::Usable);
        assert_eq!(classify(&c, "t"), CatalogClass::Unusable);
        assert_eq!(classify(&c, "v"), CatalogClass::Unusable);
        assert_eq!(classify(&c, "missing"), CatalogClass::Absent);
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn named(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("c{i:02}")).collect()
    }

    #[test]
    fn the_schema_bound_equals_the_credential_cap() {
        let manifest = |n: usize| {
            json!({"name": "c", "image": format!("r.example/c@sha256:{}", "0".repeat(64)),
                   "endpoint": "http://c:8080/mcp", "hooks": [],
                   "credentials": (0..n).map(|i| format!("c{i}")).collect::<Vec<_>>()})
        };
        assert!(validate(SchemaKind::ManifestCapability, &manifest(CREDENTIAL_CAP)).is_ok());
        assert!(
            validate(
                SchemaKind::ManifestCapability,
                &manifest(CREDENTIAL_CAP + 1)
            )
            .is_err(),
            "the schema's maxItems and CREDENTIAL_CAP must move together"
        );
    }

    #[test]
    fn plan_credentials_table() {
        let cat = catalog();
        let plan = |list: &[&str]| plan_credentials(&ids(list), &cat);
        assert_eq!(
            plan(&[]),
            Plan::default(),
            "empty in, empty plan (the exchange skips the step entirely)"
        );
        assert_eq!(
            plan(&["r", "h", "h"]),
            Plan {
                candidates: ids(&["h", "r"]),
                withheld: vec![]
            },
            "sorted and deduped; Host and Range pass"
        );
        assert_eq!(
            plan(&["v", "nope", "t", "h"]),
            Plan {
                candidates: ids(&["h"]),
                withheld: vec![
                    ("nope".into(), NotInCatalog),
                    ("t".into(), ModeNotUsable),
                    ("v".into(), ModeNotUsable)
                ],
            },
            "each id exactly one outcome; tunnel and verify are not usable; absent is absent"
        );
        // Ids are compared exactly: case variants, the empty string and the over-cap marker are just unknown ids.
        assert_eq!(
            plan(&["H", "", "*"]).withheld,
            vec![
                ("".into(), NotInCatalog),
                ("*".into(), NotInCatalog),
                ("H".into(), NotInCatalog)
            ]
        );
        // An EMPTY catalog view (SD3: a gateway nobody wired a catalog into) withholds everything.
        assert_eq!(
            plan_credentials(&ids(&["h", "r"]), &Catalog::default()),
            Plan {
                candidates: vec![],
                withheld: vec![("h".into(), NotInCatalog), ("r".into(), NotInCatalog)]
            }
        );
        // The first catalog entry with an id wins (as in jobs::credential_ids).
        let mut dup = catalog();
        dup.entries.push(entry(
            "h",
            Destination::Tunnel {
                tunnel_host: "x".into(),
                tunnel_port: 1,
            },
        ));
        assert_eq!(plan_credentials(&ids(&["h"]), &dup).candidates, ids(&["h"]));
    }

    #[test]
    fn the_cap_counts_distinct_ids_not_list_entries() {
        let boom =
            |_: &str| -> CatalogClass { panic!("the catalog must not be consulted over the cap") };
        assert_eq!(
            plan_with(&named(CREDENTIAL_CAP + 1), boom),
            Plan {
                candidates: vec![],
                withheld: vec![("*".into(), OverCap)]
            },
            "17 distinct ids: nothing usable, one over_cap marker, no catalog lookup"
        );
        // 16 distinct ids padded to 20 entries by duplicates are NOT over the cap (dedupe first).
        let mut padded = named(16);
        padded.extend(named(4));
        assert_eq!(padded.len(), 20);
        let p = plan_with(&padded, |_| CatalogClass::Usable);
        assert_eq!((p.candidates.len(), p.withheld.len()), (16, 0));
        // Positive controls: exactly 16, and 40 copies of one id.
        assert_eq!(
            plan_with(&named(16), |_| CatalogClass::Usable)
                .candidates
                .len(),
            16
        );
        assert_eq!(
            plan_with(&vec!["a".to_string(); 40], |_| CatalogClass::Usable).candidates,
            ids(&["a"])
        );
    }

    fn tool_with(credentials: Vec<String>) -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            name: "t".into(),
            image: format!("r.example/t@sha256:{}", "0".repeat(64)),
            description: "d".into(),
            args_json_schema: json!({}),
            credentials,
            resources: json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            uses: Default::default(),
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        }
    }

    #[test]
    fn the_filter_agrees_with_jobs_credential_ids() {
        let cat = catalog();
        for id in ["h", "r", "t", "v", "nope"] {
            let refused = credential_ids(&tool_with(vec![id.to_string()]), &cat).is_err();
            let plan = plan_credentials(&[id.to_string()], &cat);
            let known = cat.entries.iter().any(|e| e.id == id);
            if refused {
                assert_eq!(
                    plan.withheld,
                    vec![(id.to_string(), ModeNotUsable)],
                    "{id}: refused by the tool gate"
                );
            } else if known {
                assert_eq!(
                    plan.candidates,
                    vec![id.to_string()],
                    "{id}: accepted by the tool gate"
                );
                assert!(plan.withheld.is_empty());
            } else {
                // credential_ids deliberately ignores an absent id (catalog drift is another concern); the exchange
                // must not mint it either, so it is withheld rather than failing.
                assert_eq!(plan.withheld, vec![(id.to_string(), NotInCatalog)], "{id}");
            }
        }
    }

    // ---------- grant_credentials ----------

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Asked {
        principal: kubeclaw_store::PrincipalId,
        verb: Verb,
        resource: String,
        channel: Option<String>,
        via: Option<String>,
    }

    type Script = Box<dyn Fn(&str) -> anyhow::Result<Decision> + Send + Sync>; // clippy::type_complexity otherwise

    struct Scripted {
        asked: Mutex<Vec<Asked>>,
        script: Script,
    }

    impl Scripted {
        fn new(script: impl Fn(&str) -> anyhow::Result<Decision> + Send + Sync + 'static) -> Self {
            Self {
                asked: Mutex::new(Vec::new()),
                script: Box::new(script),
            }
        }
        fn asked(&self) -> Vec<Asked> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl PolicyEngine for Scripted {
        async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
            self.asked.lock().unwrap().push(Asked {
                principal: req.principal,
                verb: req.verb,
                resource: req.resource.0.clone(),
                channel: req.channel.as_ref().map(|c| c.0.clone()),
                via: req.via.clone(),
            });
            (self.script)(&req.resource.0)
        }
        async fn effective_grants(
            &self,
            _: kubeclaw_store::PrincipalId,
        ) -> anyhow::Result<PermissionSet> {
            unreachable!("grant_credentials never reads raw grants")
        }
    }

    fn svc() -> kubeclaw_store::PrincipalId {
        kubeclaw_store::PrincipalId(uuid::Uuid::from_u128(7))
    }

    fn deny() -> anyhow::Result<Decision> {
        Ok(Decision::Deny {
            reason: "no".into(),
        })
    }

    fn asked(id: &str) -> Asked {
        Asked {
            principal: svc(),
            verb: Verb::Invoke,
            resource: format!("credential:{id}"),
            channel: None,
            via: Some("capability:docs".into()),
        }
    }

    #[tokio::test]
    async fn grant_credentials_asks_the_exact_question_once_per_surviving_id() {
        let engine = Scripted::new(|r| {
            if r == "credential:b" {
                deny()
            } else {
                Ok(Decision::Allow)
            }
        });
        let plan = Plan {
            candidates: ids(&["a", "b", "c"]),
            withheld: vec![("z".into(), NotInCatalog)],
        };
        let eff = grant_credentials(&engine, svc(), "docs", plan)
            .await
            .unwrap();
        assert_eq!(eff.creds, ids(&["a", "c"]));
        assert_eq!(
            eff.withheld,
            vec![("b".into(), NotGranted), ("z".into(), NotInCatalog)],
            "the denied id joins the plan's withheld, sorted by id"
        );
        assert_eq!(
            engine.asked(),
            vec![asked("a"), asked("b"), asked("c")],
            "exactly {{principal, Invoke, credential:<id>, channel None, via capability:<cap>}}, sorted, one per survivor"
        );
        // All Allow, and all Deny.
        let all = Scripted::new(|_| Ok(Decision::Allow));
        let eff = grant_credentials(
            &all,
            svc(),
            "docs",
            Plan {
                candidates: ids(&["a", "b"]),
                withheld: vec![],
            },
        )
        .await
        .unwrap();
        assert_eq!((eff.creds, eff.withheld), (ids(&["a", "b"]), vec![]));
        let none = Scripted::new(|_| deny());
        let eff = grant_credentials(
            &none,
            svc(),
            "docs",
            Plan {
                candidates: ids(&["a", "b"]),
                withheld: vec![],
            },
        )
        .await
        .unwrap();
        assert_eq!(
            (eff.creds, eff.withheld),
            (
                vec![],
                vec![("a".into(), NotGranted), ("b".into(), NotGranted)]
            )
        );
    }

    #[tokio::test]
    async fn grant_credentials_makes_no_call_for_an_empty_or_over_cap_plan() {
        let engine = Scripted::new(|_| Ok(Decision::Allow));
        let eff = grant_credentials(&engine, svc(), "docs", Plan::default())
            .await
            .unwrap();
        assert_eq!(eff, Effective::default());
        let over = plan_with(&named(17), |_| CatalogClass::Usable);
        let eff = grant_credentials(&engine, svc(), "docs", over)
            .await
            .unwrap();
        assert_eq!(
            (eff.creds, eff.withheld),
            (vec![], vec![("*".into(), OverCap)])
        );
        assert!(engine.asked().is_empty(), "zero authorizer calls");
    }

    #[tokio::test]
    async fn grant_credentials_fails_whole_on_any_error() {
        let all = named(5);
        for failing in [0usize, 2, 4] {
            let bad = format!("credential:c{failing:02}");
            let engine = Scripted::new(move |r| {
                if r == bad {
                    Err(anyhow::anyhow!("db down"))
                } else {
                    Ok(Decision::Allow)
                }
            });
            let result = grant_credentials(
                &engine,
                svc(),
                "docs",
                Plan {
                    candidates: all.clone(),
                    withheld: vec![],
                },
            )
            .await;
            assert!(
                result.is_err(),
                "an Err on id #{failing} fails the whole step: no partial Effective"
            );
            assert_eq!(
                engine.asked().len(),
                failing + 1,
                "and stops asking at the first error"
            );
        }
        // Positive control: the same plan without a failing id succeeds.
        let ok = Scripted::new(|_| Ok(Decision::Allow));
        assert_eq!(
            grant_credentials(
                &ok,
                svc(),
                "docs",
                Plan {
                    candidates: all,
                    withheld: vec![]
                }
            )
            .await
            .unwrap()
            .creds
            .len(),
            5
        );
    }

    // ---------- the audit grammar ----------

    fn eff(creds: &[&str], withheld: &[(&str, WithheldReason)]) -> Effective {
        Effective {
            services: Vec::new(),
            creds: ids(creds),
            withheld: withheld.iter().map(|(i, r)| (i.to_string(), *r)).collect(),
        }
    }

    #[test]
    fn audit_reason_grammar_table() {
        assert_eq!(success_reason(&Effective::default()), "exchanged");
        assert_eq!(
            success_reason(&eff(&["a", "b"], &[])),
            "exchanged;creds=a,b"
        );
        assert_eq!(
            success_reason(&eff(&["a", "b"], &[("x", NotGranted), ("y", NotInCatalog)])),
            "exchanged;creds=a,b;withheld=x:not_granted,y:not_in_catalog"
        );
        assert_eq!(
            success_reason(&eff(&[], &[("x", NotGranted)])),
            "exchanged;withheld=x:not_granted"
        );
        assert_eq!(
            success_reason(&eff(&[], &[("*", OverCap)])),
            "exchanged;withheld=*:over_cap"
        );
        assert_eq!(
            success_reason(&eff(&[], &[("m", ModeNotUsable)])),
            "exchanged;withheld=m:mode_not_usable"
        );
        assert_eq!(
            success_reason(&eff(&["b", "a"], &[("y", NotGranted), ("x", NotGranted)])),
            "exchanged;creds=a,b;withheld=x:not_granted,y:not_granted",
            "ids are rendered sorted even if handed unsorted"
        );
        assert_eq!(
            [NotGranted, NotInCatalog, ModeNotUsable, OverCap].map(WithheldReason::as_str),
            [
                "not_granted",
                "not_in_catalog",
                "mode_not_usable",
                "over_cap"
            ]
        );
    }

    #[test]
    fn audit_reason_is_length_capped_at_whole_items() {
        // 16 withheld items of 52 bytes each; "exchanged;withheld=" is 19 bytes, so 9 whole items plus ",+7" fit.
        let long = |i: usize| format!("{i:02}{}", "x".repeat(38));
        let many = Effective {
            services: Vec::new(),
            creds: vec![],
            withheld: (0..16).map(|i| (long(i), NotGranted)).collect(),
        };
        let out = success_reason(&many);
        assert!(out.len() <= AUDIT_REASON_MAX, "{} bytes", out.len());
        assert!(out.ends_with(",+7"), "{out}");
        assert_eq!(
            out.matches(":not_granted").count(),
            9,
            "only whole id:reason items"
        );
        assert!(out.starts_with(&format!("exchanged;withheld={}:not_granted,", long(0))));
        assert_eq!(success_reason(&many), out, "deterministic");
        // Exactly at the cap is not cut; one byte over keeps zero whole items and says how many were dropped.
        let exact = Effective {
            services: Vec::new(),
            creds: vec![],
            withheld: vec![("i".repeat(481), NotGranted)],
        };
        assert_eq!(success_reason(&exact).len(), AUDIT_REASON_MAX);
        assert!(!success_reason(&exact).contains('+'));
        let over = Effective {
            services: Vec::new(),
            creds: vec![],
            withheld: vec![("i".repeat(482), NotGranted)],
        };
        assert_eq!(success_reason(&over), "exchanged;withheld=+1");
        // A creds list over the cap is cut the same way and the withheld list is then omitted.
        let creds = Effective {
            services: Vec::new(),
            creds: (0..16)
                .map(|i| format!("{i:02}{}", "y".repeat(60)))
                .collect(),
            withheld: vec![("w".into(), NotGranted)],
        };
        let out = success_reason(&creds);
        assert!(
            out.len() <= AUDIT_REASON_MAX && out.starts_with("exchanged;creds=00yyy"),
            "{out}"
        );
        let (_, tail) = out.rsplit_once(',').unwrap();
        assert!(tail.starts_with('+'), "{out}");
        assert!(!out.contains("withheld="), "{out}");
    }

    #[test]
    fn audit_ids_with_grammar_characters_render_as_a_question_mark() {
        for bad in ["a;b", "a,b", "a:b", "a=b", "a\nb", "tab\t", ""] {
            assert_eq!(
                success_reason(&eff(&[bad], &[(bad, NotGranted)])),
                "exchanged;creds=?;withheld=?:not_granted",
                "{bad:?}"
            );
        }
        assert_eq!(
            success_reason(&eff(&["a-b_c.d"], &[])),
            "exchanged;creds=a-b_c.d",
            "positive control: an ordinary id is rendered verbatim"
        );
    }

    // ---------- the authorize request shape (mutations 9, 10) ----------

    #[tokio::test]
    async fn the_request_carries_no_channel_ceiling_and_the_capability_via() {
        let engine = Scripted::new(|_| Ok(Decision::Allow));
        grant_credentials(
            &engine,
            svc(),
            "docs",
            Plan {
                candidates: ids(&["a"]),
                withheld: vec![],
            },
        )
        .await
        .unwrap();
        let got = engine.asked();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].channel, None, "service mode: no channel ceiling");
        assert_eq!(got[0].via.as_deref(), Some("capability:docs"));
    }
}
