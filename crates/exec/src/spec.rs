//! The executor spec document read from stdin.

use serde_json::Value;

pub const SPEC_VERSION: u64 = 1;

#[derive(Debug, PartialEq, Eq)]
pub struct Spec {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    pub output_max_bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    Spec(Spec),
    /// A well-formed document whose `v` this executor does not know. The payload is `v` as written.
    UnknownVersion(String),
}

/// Parse the spec document. Unknown fields are ignored. An unknown `v` is not an error (the coordinator
/// gets an `isError` result); anything else malformed is.
pub fn parse(input: &[u8]) -> Result<Parsed, String> {
    let doc: Value =
        serde_json::from_slice(input).map_err(|e| format!("spec is not valid JSON: {e}"))?;
    let obj = doc.as_object().ok_or("spec must be a JSON object")?;
    let v = obj.get("v").ok_or("spec has no \"v\"")?;
    if v.as_u64() != Some(SPEC_VERSION) {
        return Ok(Parsed::UnknownVersion(match v {
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        }));
    }
    let argv = obj
        .get("argv")
        .and_then(Value::as_array)
        .ok_or("spec has no \"argv\" array")?
        .iter()
        .map(|e| {
            e.as_str()
                .map(str::to_owned)
                .ok_or("argv elements must be strings")
        })
        .collect::<Result<Vec<_>, _>>()?;
    if argv.is_empty() {
        return Err("argv must not be empty".into());
    }
    let opt_str = |k: &str| -> Result<Option<String>, String> {
        match obj.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("\"{k}\" must be a string")),
        }
    };
    let num = |k: &str| -> Result<u64, String> {
        obj.get(k)
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("spec has no non-negative integer \"{k}\""))
    };
    Ok(Parsed::Spec(Spec {
        argv,
        stdin: opt_str("stdin")?,
        cwd: opt_str("cwd")?,
        timeout_ms: num("timeout_ms")?,
        output_max_bytes: num("output_max_bytes")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_spec() {
        let p = parse(br#"{"v":1,"argv":["/bin/echo","a"],"stdin":"x","cwd":"/tmp","timeout_ms":5,"output_max_bytes":9,"future":[1]}"#)
            .unwrap();
        assert_eq!(
            p,
            Parsed::Spec(Spec {
                argv: vec!["/bin/echo".into(), "a".into()],
                stdin: Some("x".into()),
                cwd: Some("/tmp".into()),
                timeout_ms: 5,
                output_max_bytes: 9
            })
        );
    }

    #[test]
    fn optional_fields_absent() {
        let Parsed::Spec(s) =
            parse(br#"{"v":1,"argv":["/a"],"timeout_ms":1,"output_max_bytes":1}"#).unwrap()
        else {
            panic!()
        };
        assert_eq!((s.stdin, s.cwd), (None, None));
    }

    #[test]
    fn unknown_version_is_not_an_error_and_ignores_rest() {
        assert_eq!(
            parse(br#"{"v":2,"whatever":true}"#).unwrap(),
            Parsed::UnknownVersion("2".into())
        );
        assert_eq!(
            parse(br#"{"v":"x"}"#).unwrap(),
            Parsed::UnknownVersion("\"x\"".into())
        );
    }

    #[test]
    fn malformed_documents() {
        for bad in [
            &b""[..],
            b"not json",
            b"[]",
            b"{}",
            br#"{"v":1}"#,
            br#"{"v":1,"argv":[],"timeout_ms":1,"output_max_bytes":1}"#,
            br#"{"v":1,"argv":[1],"timeout_ms":1,"output_max_bytes":1}"#,
            br#"{"v":1,"argv":["/a"],"output_max_bytes":1}"#,
            br#"{"v":1,"argv":["/a"],"timeout_ms":1}"#,
            br#"{"v":1,"argv":["/a"],"timeout_ms":1,"output_max_bytes":1,"cwd":3}"#,
        ] {
            assert!(parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }
}
