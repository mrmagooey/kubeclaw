//! Catalog `Host` path proxy: `/<id>/<path>`.

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::CredentialPosition;

use crate::client::{send, RawReq};
use crate::fixtures::{host_entry, slug, Fixtures};
use crate::plane::DataPlane;
use crate::runner::{Area, Case, Scope};
use crate::upstream::{spawn_http, Reply};

pub fn cases() -> Vec<Case> {
    vec![Case {
        name: "path_bearer_header_stamped",
        area: Area::Path,
        scope: Scope::All,
        run: |p| path_bearer_header_stamped(p).boxed(),
    }]
}

/// The broker stamps `Authorization: Bearer <secret>` on a header-position entry, strips the caller's token header and
/// forwards the path and query untouched.
fn path_bearer_header_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = format!("up-{}", slug("path_bearer_header_stamped"));
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-bearer");
        fx.entries.push(host_entry(
            &id,
            &up,
            Some("up-secret"),
            CredentialPosition::Header,
        ));
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");

        let resp = send(
            handle.workload,
            RawReq::get(&format!("/{id}/v1/x?q=1")).token(&token),
        )
        .await
        .expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(resp.text(), "up-ok");
        assert_eq!(up.hits(), 1);
        let seen = up.seen();
        assert_eq!(seen[0].target, "/v1/x?q=1");
        let auth: Vec<_> = seen[0]
            .headers
            .iter()
            .filter(|(k, _)| k == "authorization")
            .collect();
        assert_eq!(auth.len(), 1, "{:?}", seen[0].headers);
        assert_eq!(auth[0].1, "Bearer s3cret-bearer");
        assert!(
            !seen[0].headers.iter().any(|(k, _)| k == "x-kubeclaw-token"),
            "token header leaked upstream: {:?}",
            seen[0].headers
        );
    }
    .boxed()
}
