//! The one list shape of the admin REST surface (forgejo #26, #33): every `GET` that returns a collection
//! answers `{"items": [...], "next_cursor": <string|null>}` and takes `limit` (default 100, max 500) and
//! `cursor`. The cursor is opaque to clients: base64url (no padding) of a JSON array holding the keyset
//! position (the sort key of the last row returned), so the next page is "every row after that key" -- never
//! an OFFSET. A malformed cursor is a 400 naming `cursor`; `limit` outside `1..=500` is a 400 naming `limit`.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::error::AdminError;

pub const DEFAULT_LIMIT: u32 = 100;
pub const MAX_LIMIT: u32 = 500;

#[derive(Debug, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// `null` on the last page.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

/// A validated [`PageQuery`]: the effective limit and the decoded keyset position, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub limit: i64,
    pub after: Option<Vec<String>>,
}

impl PageQuery {
    pub fn resolve(&self) -> Result<Resolved, AdminError> {
        let limit = match self.limit {
            None => DEFAULT_LIMIT,
            Some(n) if (1..=MAX_LIMIT).contains(&n) => n,
            Some(_) => {
                return Err(AdminError::bad_request(
                    "invalid_limit",
                    format!("limit must be between 1 and {MAX_LIMIT}"),
                )
                .with_field("limit"))
            }
        };
        let after = self.cursor.as_deref().map(decode_cursor).transpose()?;
        Ok(Resolved {
            limit: i64::from(limit),
            after,
        })
    }
}

pub fn encode_cursor(position: &[String]) -> String {
    // Serialising a `[String]` cannot fail.
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(position).unwrap_or_default())
}

/// The one 400 for a cursor that is not one this server issued for this list.
pub fn invalid_cursor() -> AdminError {
    AdminError::bad_request("invalid_cursor", "the cursor is not valid").with_field("cursor")
}

/// Requires a decoded cursor to hold exactly `N` parts; any other length is an invalid cursor.
pub fn exactly<const N: usize>(
    after: &Option<Vec<String>>,
) -> Result<Option<&[String; N]>, AdminError> {
    match after {
        None => Ok(None),
        Some(v) => <&[String; N]>::try_from(v.as_slice())
            .map(Some)
            .map_err(|_| invalid_cursor()),
    }
}

pub fn decode_cursor(cursor: &str) -> Result<Vec<String>, AdminError> {
    let bad = invalid_cursor;
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| bad())?;
    let position: Vec<String> = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    if position.is_empty() {
        return Err(bad());
    }
    Ok(position)
}

impl<T> Page<T> {
    /// For a store query that already applied the keyset and fetched `limit + 1` rows: the extra row only
    /// says "there is more"; the cursor is the key of the last row kept.
    pub fn from_probe(mut rows: Vec<T>, limit: i64, key: impl Fn(&T) -> Vec<String>) -> Page<T> {
        let limit = limit.max(0) as usize;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next_cursor = if more {
            rows.last().map(|r| encode_cursor(&key(r)))
        } else {
            None
        };
        Page {
            items: rows,
            next_cursor,
        }
    }

    /// Maps the items, keeping the cursor.
    pub fn map<U>(self, f: impl FnMut(T) -> U) -> Page<U> {
        Page {
            items: self.items.into_iter().map(f).collect(),
            next_cursor: self.next_cursor,
        }
    }

    /// For small, configuration-sized collections the store returns whole: sorts by `key` (which must be
    /// unique), drops everything up to the cursor and slices one page.
    pub fn from_all(mut rows: Vec<T>, page: &Resolved, key: impl Fn(&T) -> Vec<String>) -> Page<T> {
        rows.sort_by_cached_key(|r| key(r));
        let rows: Vec<T> = match &page.after {
            Some(after) => rows.into_iter().filter(|r| &key(r) > after).collect(),
            None => rows,
        };
        Page::from_probe(rows, page.limit, key)
    }
}

/// Keyset position of a `(created_at, id)` ordering. Postgres stores microseconds, so the epoch-micros round trip is
/// lossless.
pub fn ts_id_key(ts: chrono::DateTime<chrono::Utc>, id: uuid::Uuid) -> Vec<String> {
    vec![ts.timestamp_micros().to_string(), id.to_string()]
}

pub fn parse_ts_id(
    after: &Option<Vec<String>>,
) -> Result<Option<(chrono::DateTime<chrono::Utc>, uuid::Uuid)>, AdminError> {
    let Some(pos) = after else { return Ok(None) };
    // Years 1..=9999 only: chrono accepts far wider values than Postgres, which would turn a forged cursor into a 500.
    const MIN_MICROS: i64 = -62_135_596_800_000_000;
    const MAX_MICROS: i64 = 253_402_300_799_999_999;
    let parsed = match pos.as_slice() {
        [micros, id] => micros
            .parse::<i64>()
            .ok()
            .filter(|m| (MIN_MICROS..=MAX_MICROS).contains(m))
            .and_then(chrono::DateTime::from_timestamp_micros)
            .zip(uuid::Uuid::parse_str(id).ok()),
        _ => None,
    };
    parsed.map(Some).ok_or_else(invalid_cursor)
}

/// `Query` whose rejection is the admin JSON error instead of axum's plain text.
pub struct AdminQuery<T>(pub T);

#[axum::async_trait]
impl<S, T> FromRequestParts<S> for AdminQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        axum::extract::Query::<T>::try_from_uri(&parts.uri)
            .map(|q| AdminQuery(q.0))
            .map_err(|_| {
                AdminError::bad_request("invalid_query", "a query parameter is missing or invalid")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(limit: Option<u32>, cursor: Option<&str>) -> PageQuery {
        PageQuery {
            limit,
            cursor: cursor.map(str::to_string),
        }
    }

    #[test]
    fn cursor_round_trips() {
        let pos = vec!["alice".to_string(), "7".to_string()];
        assert_eq!(decode_cursor(&encode_cursor(&pos)).unwrap(), pos);
    }

    #[test]
    fn malformed_cursors_name_the_cursor_field() {
        for bad in [
            "!!!",
            "bm90LWpzb24",
            &URL_SAFE_NO_PAD.encode("[]"),
            &URL_SAFE_NO_PAD.encode("{\"a\":1}"),
        ] {
            let e = decode_cursor(bad).unwrap_err();
            assert_eq!(e.status, axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(e.field.as_deref(), Some("cursor"), "{bad}");
        }
    }

    #[test]
    fn ts_id_cursor_round_trips_microseconds() {
        let ts = chrono::DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap();
        let id = uuid::Uuid::new_v4();
        let got = parse_ts_id(&Some(ts_id_key(ts, id))).unwrap().unwrap();
        assert_eq!(got, (ts, id));
        assert!(parse_ts_id(&Some(vec!["x".into()])).is_err());
        let id = uuid::Uuid::new_v4().to_string();
        for m in [
            "-9223372036854775808",
            "9223372036854775807",
            "253402300800000000",
        ] {
            assert!(
                parse_ts_id(&Some(vec![m.into(), id.clone()])).is_err(),
                "{m}"
            );
        }
    }

    #[test]
    fn exactly_requires_the_expected_length() {
        let one = Some(vec!["a".to_string()]);
        assert!(exactly::<1>(&one).unwrap().is_some());
        assert!(exactly::<1>(&None).unwrap().is_none());
        assert!(exactly::<2>(&one).is_err());
        assert!(exactly::<1>(&Some(vec!["a".into(), "b".into()])).is_err());
    }

    #[test]
    fn limit_defaults_to_100_and_is_bounded() {
        assert_eq!(q(None, None).resolve().unwrap().limit, 100);
        assert_eq!(q(Some(1), None).resolve().unwrap().limit, 1);
        assert_eq!(q(Some(500), None).resolve().unwrap().limit, 500);
        for bad in [0, 501] {
            let e = q(Some(bad), None).resolve().unwrap_err();
            assert_eq!(e.status, axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(e.field.as_deref(), Some("limit"));
        }
    }

    #[test]
    fn from_all_pages_every_row_exactly_once_and_ends_with_null() {
        let rows: Vec<String> = ["d", "a", "c", "b", "e"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let r = q(Some(2), cursor.as_deref()).resolve().unwrap();
            let page = Page::from_all(rows.clone(), &r, |s| vec![s.clone()]);
            seen.extend(page.items);
            pages += 1;
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, ["a", "b", "c", "d", "e"]);
        assert_eq!(pages, 3);
    }

    #[test]
    fn exact_fit_has_no_next_cursor() {
        let r = q(Some(2), None).resolve().unwrap();
        let page = Page::from_all(vec!["a".to_string(), "b".to_string()], &r, |s| {
            vec![s.clone()]
        });
        assert!(page.next_cursor.is_none());
        assert_eq!(
            serde_json::to_value(&page).unwrap()["next_cursor"],
            serde_json::Value::Null
        );
    }
}
