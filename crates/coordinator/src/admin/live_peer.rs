//! The live arguments of an approval another coordinator holds (HA R10, decision 9).
//!
//! The arguments and recorded resources of a pending live approval exist only in the registry of the replica that runs its turn (the
//! stored row keeps the digest, never the arguments). A delegate, an owner or a stream served by another replica asks that replica through
//! `POST /v1/peer/live-approvals` (gateway listener, authenticated by a peer token minted from the shared keyring). Callers pass their own
//! registry: what it holds is answered from it, with no query and no call; only the rest goes to the owners.
//!
//! Every failure of any step (no owner row, an owner that is not alive, a connect failure, a timeout, a bad answer) omits the entry: no
//! arguments and so no `can_decide`, never an error to the caller. Answers are cached for [`LIVE_CACHE_TTL`] (at most
//! [`LIVE_CACHE_MAX`] entries), failures too, so a page of approvals of an unreachable owner costs one attempt, not one per item.
//! An owner that answered "not here" is not cached: its entry may only not be published yet. Answer bodies are never logged.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use kubeclaw_broker::KeyRing;
use kubeclaw_store::coordinator_instance::alive_peers;
use sqlx::PgPool;
use uuid::Uuid;

use crate::forward::{
    Forwarder, PeerAddr, PeerRequest, Port, LIVE_APPROVALS_PATH, LIVE_FETCH_MAX_IDS, PEER_HEADER,
};
use crate::turn::approval::ApprovalRegistry;

/// How long a fetched answer (or a failure) is reused.
pub const LIVE_CACHE_TTL: Duration = Duration::from_secs(5);
/// The most answers held at once.
pub const LIVE_CACHE_MAX: usize = 256;
/// The longest one call to one owner may take, connect and answer together: a frozen owner never hangs the caller.
const CALL_TIMEOUT: Duration = Duration::from_secs(4);
/// The largest answer read from an owner.
const ANSWER_MAX_BYTES: usize = 8 * 1024 * 1024;

/// What an owner's registry holds of one live approval.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveEntry {
    /// The digested canonical arguments text.
    pub canonical: String,
    /// The `invoke` resources the gate recorded (`None`: it recorded none).
    pub required: Option<Vec<String>>,
}

/// The request body of the fetch.
#[derive(serde::Serialize)]
struct Ask<'a> {
    ids: &'a [Uuid],
}

/// The answer: entries by approval id.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    entries: HashMap<String, LiveEntry>,
}

struct Slot {
    at: Instant,
    /// `None`: the fetch failed (fail closed).
    entry: Option<LiveEntry>,
}

pub struct LivePeer {
    forwarder: Arc<Forwarder>,
    pool: PgPool,
    keyring: KeyRing,
    cache: Mutex<HashMap<Uuid, Slot>>,
}

/// What the owners made of one id.
enum Fetched {
    Entry(LiveEntry),
    /// The owner is reachable and does not hold it (yet).
    Absent,
    Failed,
}

impl LivePeer {
    pub fn new(forwarder: Arc<Forwarder>, pool: PgPool, keyring: KeyRing) -> Arc<Self> {
        Arc::new(Self {
            forwarder,
            pool,
            keyring,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// What `local` holds of `ids`: published, unexpired entries only.
    pub fn local(local: &ApprovalRegistry, ids: &[Uuid]) -> HashMap<Uuid, LiveEntry> {
        let mut out = HashMap::new();
        for id in ids {
            if let Some((_, canonical)) = local.get(*id) {
                let required = local.required_of(*id);
                out.insert(
                    *id,
                    LiveEntry {
                        canonical,
                        required,
                    },
                );
            }
        }
        out
    }

    /// The live entries of `ids`: this replica's from `local`, the rest from the replicas that own them (one call per owner and 64 ids).
    /// An id with no entry in the answer has none to show.
    pub async fn fetch(&self, local: &ApprovalRegistry, ids: &[Uuid]) -> HashMap<Uuid, LiveEntry> {
        let mut out = Self::local(local, ids);
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if out.contains_key(id) || !seen.insert(*id) {
                continue;
            }
            match self.cached(*id) {
                Some(Some(entry)) => {
                    out.insert(*id, entry);
                }
                Some(None) => {}
                None => missing.push(*id),
            }
        }
        if missing.is_empty() {
            return out;
        }
        for (id, fetched) in self.ask_owners(&missing).await {
            match fetched {
                Fetched::Entry(entry) => {
                    self.remember(id, Some(entry.clone()));
                    out.insert(id, entry);
                }
                Fetched::Failed => self.remember(id, None),
                Fetched::Absent => {}
            }
        }
        out
    }

    /// [`Self::fetch`] for one id.
    pub async fn get_one(&self, local: &ApprovalRegistry, id: Uuid) -> Option<LiveEntry> {
        self.fetch(local, &[id]).await.remove(&id)
    }

    fn cached(&self, id: Uuid) -> Option<Option<LiveEntry>> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let slot = cache.get(&id)?;
        (slot.at.elapsed() < LIVE_CACHE_TTL).then(|| slot.entry.clone())
    }

    fn remember(&self, id: Uuid, entry: Option<LiveEntry>) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= LIVE_CACHE_MAX && !cache.contains_key(&id) {
            cache.retain(|_, s| s.at.elapsed() < LIVE_CACHE_TTL);
        }
        if cache.len() >= LIVE_CACHE_MAX && !cache.contains_key(&id) {
            let oldest = cache.iter().min_by_key(|(_, s)| s.at).map(|(k, _)| *k);
            if let Some(k) = oldest {
                cache.remove(&k);
            }
        }
        cache.insert(
            id,
            Slot {
                at: Instant::now(),
                entry,
            },
        );
    }

    /// Test hook: every cached answer is made `by` older, so a test crosses [`LIVE_CACHE_TTL`] without waiting.
    #[doc(hidden)]
    pub fn age_cache(&self, by: Duration) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        for slot in cache.values_mut() {
            if let Some(older) = slot.at.checked_sub(by) {
                slot.at = older;
            }
        }
    }

    /// Asks each owner once per 64 ids. An id whose owner is not known, not alive or not reachable is `Failed`; a store error while
    /// looking owners up answers nothing at all (nothing is cached for it).
    async fn ask_owners(&self, ids: &[Uuid]) -> Vec<(Uuid, Fetched)> {
        let owners =
            match kubeclaw_store::approval_request::owners_of_approvals(&self.pool, ids).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!(error = %e, "live approvals: the owner lookup failed");
                    return Vec::new();
                }
            };
        let me = self.forwarder.me();
        let peers = match alive_peers(&self.pool, me).await {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|r| PeerAddr::from_row(r).ok())
                .map(|p| (p.instance, p))
                .collect::<HashMap<_, _>>(),
            Err(e) => {
                tracing::warn!(error = %e, "live approvals: the peer lookup failed");
                return Vec::new();
            }
        };
        let mut by_owner: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        let mut owned = HashSet::new();
        for (id, owner) in owners {
            owned.insert(id);
            by_owner.entry(owner).or_default().push(id);
        }
        let mut out: Vec<(Uuid, Fetched)> = ids
            .iter()
            .filter(|id| !owned.contains(id))
            .map(|id| (*id, Fetched::Failed))
            .collect();
        let mut calls = Vec::new();
        for (owner, mut group) in by_owner {
            if owner == me {
                // The local registry answered already: not here means not published yet.
                out.extend(group.into_iter().map(|id| (id, Fetched::Absent)));
                continue;
            }
            let Some(peer) = peers.get(&owner) else {
                out.extend(group.into_iter().map(|id| (id, Fetched::Failed)));
                continue;
            };
            group.sort();
            for chunk in group.chunks(LIVE_FETCH_MAX_IDS) {
                calls.push(self.call(peer, chunk.to_vec()));
            }
        }
        for settled in futures::future::join_all(calls).await {
            out.extend(settled);
        }
        out
    }

    /// One `POST` to `peer` for `ids`; every id of the chunk gets an outcome.
    async fn call(&self, peer: &PeerAddr, ids: Vec<Uuid>) -> Vec<(Uuid, Fetched)> {
        let failed = |ids: Vec<Uuid>| ids.into_iter().map(|id| (id, Fetched::Failed)).collect();
        let answered = tokio::time::timeout(CALL_TIMEOUT, self.exchange(peer, &ids)).await;
        let mut entries = match answered {
            Ok(Ok(entries)) => entries,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, peer = %peer.instance, "live approvals: the owner could not be asked");
                return failed(ids);
            }
            Err(_elapsed) => {
                tracing::warn!(peer = %peer.instance, "live approvals: the owner did not answer in time");
                return failed(ids);
            }
        };
        ids.into_iter()
            .map(|id| match entries.remove(&id) {
                Some(entry) => (id, Fetched::Entry(entry)),
                None => (id, Fetched::Absent),
            })
            .collect()
    }

    /// The owner's entries for `ids`; an entry for an id that was not asked is dropped.
    async fn exchange(
        &self,
        peer: &PeerAddr,
        ids: &[Uuid],
    ) -> anyhow::Result<HashMap<Uuid, LiveEntry>> {
        let token = self.keyring.mint_peer(self.forwarder.me())?;
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static(PEER_HEADER),
            HeaderValue::from_str(&token)?,
        );
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let req = PeerRequest {
            method: Method::POST,
            path_and_query: LIVE_APPROVALS_PATH.to_owned(),
            headers,
            body: serde_json::to_vec(&Ask { ids })?.into(),
        };
        let response = self
            .forwarder
            .send(peer, Port::Gateway, req)
            .await
            .map_err(|e| anyhow::anyhow!("the peer call failed: {e:?}"))?;
        if response.status != StatusCode::OK {
            anyhow::bail!("the peer answered {}", response.status);
        }
        let bytes = axum::body::to_bytes(response.body, ANSWER_MAX_BYTES).await?;
        let answer: Answer = serde_json::from_slice(&bytes)?;
        let asked: HashSet<Uuid> = ids.iter().copied().collect();
        Ok(answer
            .entries
            .into_iter()
            .filter_map(|(k, v)| Uuid::parse_str(&k).ok().map(|id| (id, v)))
            .filter(|(id, _)| asked.contains(id))
            .collect())
    }
}

/// The live entries of `ids` the registry of this process does not hold, asked of their owners; empty without a [`LivePeer`] (single
/// mode: the registry answers alone, and callers ask this only after a registry miss).
pub(crate) async fn fetch_missing(
    state: &super::AdminState,
    ids: &[Uuid],
) -> HashMap<Uuid, LiveEntry> {
    match &state.live_peer {
        Some(peer) if !ids.is_empty() => peer.fetch(state.turns.approvals(), ids).await,
        _ => HashMap::new(),
    }
}

/// [`fetch_missing`] for one id.
pub(crate) async fn fetch_one(state: &super::AdminState, id: Uuid) -> Option<LiveEntry> {
    fetch_missing(state, &[id]).await.remove(&id)
}

/// Whether `entry`'s arguments are the ones whose digest is `sha256` (the stored row's): a peer's text that does not match is never shown.
pub(crate) fn matches_digest(entry: &LiveEntry, sha256: &str) -> bool {
    crate::turn::approval::arguments_sha256(&entry.canonical) == sha256
}
