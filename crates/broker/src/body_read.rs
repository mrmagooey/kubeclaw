//! The bounded request-body reader: a size cap, a total deadline and a minimum transfer rate, so a client that
//! trickles a body cannot hold its reservation for long.

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use http_body_util::BodyExt;
use tokio::time::{interval_at, Instant, MissedTickBehavior};

use crate::Limits;

/// A chunked body (no declared length) is only held to the rate floor once this much has arrived.
const CHUNKED_FLOOR_AFTER_BYTES: u64 = 256 * 1024;

/// Why a body was not read to its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    TooLarge,
    Malformed,
    Deadline,
    TooSlow,
}

impl ReadError {
    pub fn status(&self) -> StatusCode {
        match self {
            ReadError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ReadError::Malformed => StatusCode::BAD_REQUEST,
            ReadError::Deadline | ReadError::TooSlow => StatusCode::REQUEST_TIMEOUT,
        }
    }

    /// The opaque text sent to the client.
    pub fn public(&self) -> &'static str {
        match self {
            ReadError::TooLarge => "request too large",
            ReadError::Malformed => "bad request body",
            ReadError::Deadline | ReadError::TooSlow => "request timeout",
        }
    }
}

/// Whether the transfer rate so far warrants aborting. Never before `rate_floor_after`. With a declared length,
/// only when the rate is under the floor and the rest could not arrive before the deadline at that rate; without
/// one, when more than 256 KiB has arrived and the rate is under the floor.
pub(crate) fn floor_aborts(
    received: u64,
    elapsed: Duration,
    declared: Option<u64>,
    limits: &Limits,
) -> bool {
    if elapsed < limits.rate_floor_after {
        return false;
    }
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return false;
    }
    let rate = received as f64 / secs;
    if rate >= limits.rate_floor_bytes_per_s as f64 {
        return false;
    }
    match declared {
        Some(n) => {
            let remaining = n.saturating_sub(received);
            if remaining == 0 {
                return false;
            }
            if rate <= 0.0 {
                return true;
            }
            let needed = remaining as f64 / rate;
            let left = limits.body_deadline.as_secs_f64() - secs;
            needed > left
        }
        None => received > CHUNKED_FLOOR_AFTER_BYTES,
    }
}

/// Reads the whole body into one buffer.
pub async fn read_body(
    body: Body,
    declared: Option<u64>,
    limits: &Limits,
) -> Result<Bytes, ReadError> {
    if declared.is_some_and(|n| n > limits.body_max_bytes as u64) {
        return Err(ReadError::TooLarge);
    }
    match tokio::time::timeout(limits.body_deadline, read_frames(body, declared, limits)).await {
        Ok(r) => r,
        Err(_) => Err(ReadError::Deadline),
    }
}

async fn read_frames(
    mut body: Body,
    declared: Option<u64>,
    limits: &Limits,
) -> Result<Bytes, ReadError> {
    let start = Instant::now();
    let mut checks = interval_at(start + limits.rate_floor_after, Duration::from_secs(1));
    checks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // A declared length was reserved against the budget before this read, so the buffer is sized once to it (never above the
    // cap); a chunked body grows as it arrives.
    let mut buf: Vec<u8> = match declared {
        Some(n) => Vec::with_capacity(n.min(limits.body_max_bytes as u64) as usize),
        None => Vec::new(),
    };
    loop {
        tokio::select! {
            frame = body.frame() => match frame {
                None => return Ok(Bytes::from(buf)),
                Some(Err(_)) => return Err(ReadError::Malformed),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        if buf.len() + data.len() > limits.body_max_bytes {
                            return Err(ReadError::TooLarge);
                        }
                        buf.extend_from_slice(&data);
                    }
                }
            },
            _ = checks.tick() => {
                if floor_aborts(buf.len() as u64, start.elapsed(), declared, limits) {
                    return Err(ReadError::TooSlow);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn chunks(sizes: Vec<usize>) -> Body {
        Body::from_stream(stream::iter(
            sizes
                .into_iter()
                .map(|n| Ok::<_, std::io::Error>(Bytes::from(vec![7u8; n]))),
        ))
    }

    /// One KiB per second, for `n` seconds, then a pause forever when `forever`.
    fn trickle(n: usize, forever: bool) -> Body {
        let s = stream::unfold(0usize, move |i| async move {
            if i < n {
                tokio::time::sleep(secs(1)).await;
                Some((Ok::<_, std::io::Error>(Bytes::from(vec![1u8; 1024])), i + 1))
            } else if forever {
                std::future::pending().await
            } else {
                None
            }
        });
        Body::from_stream(s)
    }

    #[tokio::test]
    async fn a_body_within_the_cap_is_returned_whole() {
        let l = Limits::default();
        let got = read_body(chunks(vec![100, 200, 300]), Some(600), &l)
            .await
            .unwrap();
        assert_eq!(got.len(), 600);
        let empty = read_body(Body::empty(), Some(0), &l).await.unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn a_body_over_the_cap_while_reading_is_too_large() {
        let l = Limits::default();
        let cap = l.body_max_bytes;
        let err = read_body(chunks(vec![cap / 2, cap / 2, 1]), None, &l)
            .await
            .unwrap_err();
        assert_eq!(err, ReadError::TooLarge);
        assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(err.public(), "request too large");
        // Exactly at the cap is fine.
        assert_eq!(
            read_body(chunks(vec![cap / 2, cap / 2]), None, &l)
                .await
                .unwrap()
                .len(),
            cap
        );
    }

    #[tokio::test]
    async fn a_failing_stream_is_malformed() {
        let s = stream::iter(vec![
            Ok(Bytes::from_static(b"abc")),
            Err(std::io::Error::other("x")),
        ]);
        let err = read_body(Body::from_stream(s), None, &Limits::default())
            .await
            .unwrap_err();
        assert_eq!(err, ReadError::Malformed);
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.public(), "bad request body");
    }

    #[tokio::test(start_paused = true)]
    async fn the_body_deadline_is_408() {
        let s = stream::pending::<Result<Bytes, std::io::Error>>();
        let err = read_body(Body::from_stream(s), None, &Limits::default())
            .await
            .unwrap_err();
        assert_eq!(err, ReadError::Deadline);
        assert_eq!(err.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(err.public(), "request timeout");
    }

    #[tokio::test(start_paused = true)]
    async fn a_trickled_body_is_aborted_by_the_floor() {
        let start = Instant::now();
        let err = read_body(trickle(100, true), Some(1024 * 1024), &Limits::default())
            .await
            .unwrap_err();
        assert_eq!(err, ReadError::TooSlow);
        assert_eq!(err.status(), StatusCode::REQUEST_TIMEOUT);
        let took = start.elapsed();
        assert!(took >= secs(5) && took < secs(8), "{took:?}");
    }

    #[test]
    fn floor_aborts_table() {
        let l = Limits::default();
        let kib = 1024u64;
        // Before the grace period: never.
        assert!(!floor_aborts(0, secs(4), Some(1024 * kib), &l));
        assert!(!floor_aborts(0, secs(4), None, &l));
        // Declared and fast enough: never.
        assert!(!floor_aborts(1024 * kib, secs(10), Some(2048 * kib), &l));
        // Declared, slow but able to finish: 100 KiB declared, 60 KiB at 5 s.
        assert!(!floor_aborts(60 * kib, secs(5), Some(100 * kib), &l));
        // Declared, slow and unable to finish.
        assert!(floor_aborts(5 * kib, secs(5), Some(1024 * kib), &l));
        // Nothing received at all.
        assert!(floor_aborts(0, secs(5), Some(100 * kib), &l));
        assert!(!floor_aborts(0, secs(5), None, &l));
        // Chunked, slow, over 256 KiB: aborted; under it: not.
        assert!(floor_aborts(257 * kib, secs(10), None, &l));
        assert!(floor_aborts(257 * kib, secs(60), None, &l));
        assert!(!floor_aborts(200 * kib, secs(60), None, &l));
        // Chunked, over 256 KiB but fast: not.
        assert!(!floor_aborts(2048 * kib, secs(10), None, &l));
        // A complete declared body is never aborted.
        assert!(!floor_aborts(100 * kib, secs(30), Some(100 * kib), &l));
    }

    #[tokio::test(start_paused = true)]
    async fn a_small_body_that_can_still_finish_is_not_aborted() {
        // 100 KiB declared, 60 KiB by 4 s (12 KiB/s at the first check, well under the floor), the rest by 7 s.
        let s = stream::unfold(0u32, |i| async move {
            match i {
                0 => {
                    tokio::time::sleep(secs(4)).await;
                    Some((
                        Ok::<_, std::io::Error>(Bytes::from(vec![0u8; 60 * 1024])),
                        1,
                    ))
                }
                1 => {
                    tokio::time::sleep(secs(3)).await;
                    Some((Ok(Bytes::from(vec![0u8; 40 * 1024])), 2))
                }
                _ => None,
            }
        });
        let got = read_body(Body::from_stream(s), Some(100 * 1024), &Limits::default())
            .await
            .unwrap();
        assert_eq!(got.len(), 100 * 1024);
    }

    #[tokio::test]
    async fn a_client_that_goes_away_mid_body_is_malformed() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
        tx.send(Ok(Bytes::from_static(b"part"))).await.unwrap();
        tx.send(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "gone",
        )))
        .await
        .unwrap();
        let body = Body::from_stream(tokio_stream_like(rx));
        let err = read_body(body, Some(100), &Limits::default())
            .await
            .unwrap_err();
        assert_eq!(err, ReadError::Malformed);
    }

    fn tokio_stream_like(
        rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
    ) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
        stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) })
    }
}
