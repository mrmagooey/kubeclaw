//! A starter for the conventions world that serves only the discovery lists (the real launcher is exercised by `caller_discovery.rs`):
//! three tools and three profiles, so the paging walk and the shape checks have rows. A start is refused as unavailable, which is what
//! a world without a starter answered before.

use std::sync::{Arc, Weak};

use kubeclaw_coordinator::turn::agent::api::{
    ApiRefusal, ApiRunStarter, ApiStartOutcome, ApiStartRequest,
};
use kubeclaw_coordinator::turn::agent::discovery::{ProfileOffer, ToolOffer};
use kubeclaw_store::PrincipalId;
use serde_json::json;

struct Stub;

#[async_trait::async_trait]
impl ApiRunStarter for Stub {
    async fn start(&self, _request: ApiStartRequest) -> ApiStartOutcome {
        ApiStartOutcome::Refused(ApiRefusal::Unavailable)
    }
    async fn callable_tools(
        &self,
        _principal: PrincipalId,
        _filter: &kubeclaw_coordinator::turn::agent::discovery::ToolFilter,
    ) -> anyhow::Result<Vec<ToolOffer>> {
        Ok(["s1", "s2", "s3"]
            .into_iter()
            .map(|n| ToolOffer {
                name: n.to_string(),
                description: format!("tool {n}"),
                args_json_schema: json!({"type": "object"}),
                requires_approval: n == "s3",
            })
            .collect())
    }
    async fn startable_profiles(
        &self,
        _principal: PrincipalId,
    ) -> anyhow::Result<Vec<ProfileOffer>> {
        Ok(["s1", "s2", "s3"]
            .into_iter()
            .map(|n| ProfileOffer {
                name: n.to_string(),
                description: format!("profile {n}"),
                default_deadline_secs: 300,
                tools: vec!["s1".into()],
            })
            .collect())
    }
}

/// The stub's `Weak` (the admin state holds a `Weak`); the strong reference is leaked for the life of the test process.
pub(super) fn weak() -> Weak<dyn ApiRunStarter> {
    let strong: Arc<dyn ApiRunStarter> = Arc::new(Stub);
    let weak = Arc::downgrade(&strong);
    Box::leak(Box::new(strong));
    weak
}
