//! What the plane's HTTP codec answers for request bytes no handler ever sees (C5): malformed heads and framing.
//! `errors_codec_refusals_match` holds the bytes both planes refuse or serve the same way. The bytes Envoy's codec
//! treats differently from hyper are in `errors_codec_laxity_differences`, with the Rust plane's answers; the Envoy
//! plane lists that case on the allow-list and `envoy_codec_answers_are_pinned` (cases/envoy.rs) pins its own answers.

use futures_util::future::BoxFuture;
use futures_util::FutureExt;

use crate::client::send_raw;
use crate::contract::NOT_FOUND;
use crate::fixtures::Fixtures;
use crate::plane::DataPlane;
use crate::runner::{Area, Case, Scope};

pub fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "errors_codec_refusals_match",
            area: Area::Errors,
            scope: Scope::All,
            run: |p| errors_codec_refusals_match(p).boxed(),
        },
        Case {
            name: "errors_codec_laxity_differences",
            area: Area::Errors,
            scope: Scope::All,
            run: |p| errors_codec_laxity_differences(p).boxed(),
        },
    ]
}

/// What a raw request is answered with: a status and either an empty body or the catalog's 404 text.
pub struct Probe {
    pub what: &'static str,
    pub bytes: &'static [u8],
    pub status: u16,
    /// `NOT_FOUND` for a request that reached the handler, `""` for a codec refusal, or the given text.
    pub body: &'static str,
}

/// Both planes: refused with an empty 400, or served and answered 404 by the catalog.
pub const MATCHING: &[Probe] = &[
    Probe {
        what: "unknown transfer-encoding",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\ntransfer-encoding: bad\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "two different content-length values",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\ncontent-length: 6\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "non-numeric content-length",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\ncontent-length: abc\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "space inside a header name",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\nbad name: x\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "space before the colon",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\nx-a : x\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "NUL in a header value",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\nx-a: b\0c\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "method that is not a token",
        bytes: b"G@T /x HTTP/1.1\r\nhost: a\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "obsolete line folding",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\n x-fold: y\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "a fourth word in the request line",
        bytes: b"GET /x y HTTP/1.1\r\nhost: a\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "HTTP/1.0 without a host header is served",
        bytes: b"GET /x HTTP/1.0\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "non-ASCII header value is accepted",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\nx-a: \xff\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "two host headers: served",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\nhost: b\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "absolute-form target: served by its path",
        bytes: b"GET http://other.test/x HTTP/1.1\r\nhost: a\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
];

/// Rust plane only: bytes hyper serves or refuses differently from Envoy's codec.
pub const DIFFERENCES: &[Probe] = &[
    Probe {
        what: "HTTP/1.1 without a host header is served",
        bytes: b"GET /x HTTP/1.1\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "a host header with a space is served",
        bytes: b"GET /x HTTP/1.1\r\nhost: a b\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "content-length together with chunked is served as chunked",
        bytes: b"GET /x HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "an HTTP version that does not exist",
        bytes: b"GET /x HTTP/2.0\r\nhost: a\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "two spaces in the request line are refused",
        bytes: b"GET  /x  HTTP/1.1\r\nhost: a\r\n\r\n",
        status: 400,
        body: "",
    },
    Probe {
        what: "a broken chunk header is never read: the decision is made on the headers",
        bytes: b"POST /x HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "asterisk-form OPTIONS is answered by the catalog",
        bytes: b"OPTIONS * HTTP/1.1\r\nhost: a\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
    Probe {
        what: "asterisk-form GET is answered by the catalog",
        bytes: b"GET * HTTP/1.1\r\nhost: a\r\n\r\n",
        status: 404,
        body: NOT_FOUND,
    },
];

/// Starts a plane with no entries and sends every probe on its own connection.
pub async fn run_probes(plane: &dyn DataPlane, probes: &[Probe]) {
    let handle = plane.start(Fixtures::new()).await.expect("plane starts");
    for p in probes {
        let r = send_raw(handle.workload, p.bytes)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", p.what));
        assert_eq!(
            (r.status, r.text().as_str()),
            (p.status, p.body),
            "{}",
            p.what
        );
    }
}

/// Bytes a codec refuses are an empty 400 and bytes it accepts reach the handler, on every plane.
fn errors_codec_refusals_match(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { run_probes(plane, MATCHING).await }.boxed()
}

/// The Rust plane's answers for the bytes Envoy's codec reads differently (see `DIFFERENCES`).
fn errors_codec_laxity_differences(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { run_probes(plane, DIFFERENCES).await }.boxed()
}
