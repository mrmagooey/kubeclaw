//! Configuration of the run file export: the environment variables of the export section of the install guide. Read by the wiring
//! (not `CoordinatorConfig`), the way the speech settings are; an install that leaves `KUBECLAW_EXPORTS` unset behaves as before.

use kubeclaw_store::run_export::ExportCaps;
use std::ffi::OsString;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

pub const EXPORTS_VAR: &str = "KUBECLAW_EXPORTS";
pub const ENDPOINT_VAR: &str = "KUBECLAW_EXPORT_S3_ENDPOINT";
pub const REGION_VAR: &str = "KUBECLAW_EXPORT_S3_REGION";
pub const BUCKET_VAR: &str = "KUBECLAW_EXPORT_S3_BUCKET";
pub const PREFIX_VAR: &str = "KUBECLAW_EXPORT_S3_PREFIX";
pub const ACCESS_KEY_VAR: &str = "KUBECLAW_EXPORT_S3_ACCESS_KEY_ID";
pub const SECRET_KEY_VAR: &str = "KUBECLAW_EXPORT_S3_SECRET_ACCESS_KEY";
pub const FILE_MAX_VAR: &str = "KUBECLAW_EXPORT_FILE_MAX_BYTES";
pub const TASK_MAX_VAR: &str = "KUBECLAW_EXPORT_TASK_MAX_BYTES";
pub const PRINCIPAL_MAX_VAR: &str = "KUBECLAW_EXPORT_PRINCIPAL_MAX_BYTES";
pub const TOTAL_MAX_VAR: &str = "KUBECLAW_EXPORT_TOTAL_MAX_BYTES";
pub const RETAIN_VAR: &str = "KUBECLAW_EXPORT_RETAIN_SECONDS";

pub const DEFAULT_PREFIX: &str = "kubeclaw-exports";
pub const DEFAULT_FILE_MAX_BYTES: u64 = 1_073_741_824;
pub const DEFAULT_TASK_MAX_BYTES: u64 = 1_073_741_824;
pub const DEFAULT_PRINCIPAL_MAX_BYTES: u64 = 10_737_418_240;
pub const DEFAULT_TOTAL_MAX_BYTES: u64 = 107_374_182_400;
pub const DEFAULT_RETAIN_SECONDS: u64 = 259_200;
const SIZE_RANGE: std::ops::RangeInclusive<u64> = 1_048_576..=17_179_869_184;
const RETAIN_RANGE: std::ops::RangeInclusive<u64> = 3600..=7_776_000;

/// The export settings; present only when exports are on.
#[derive(Clone, PartialEq, Eq)]
pub struct ExportConfig {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub file_max_bytes: u64,
    pub task_max_bytes: u64,
    pub principal_max_bytes: u64,
    pub total_max_bytes: u64,
    pub retain: Duration,
}

impl std::fmt::Debug for ExportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportConfig")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field("file_max_bytes", &self.file_max_bytes)
            .field("task_max_bytes", &self.task_max_bytes)
            .field("principal_max_bytes", &self.principal_max_bytes)
            .field("total_max_bytes", &self.total_max_bytes)
            .field("retain", &self.retain)
            .finish()
    }
}

type Lookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The value of `var`: unset or empty is `None`; a value that is not UTF-8 is an error naming the variable.
fn read(lookup: Lookup<'_>, var: &str) -> anyhow::Result<Option<String>> {
    match lookup(var) {
        None => Ok(None),
        Some(v) if v.is_empty() => Ok(None),
        Some(v) => v
            .into_string()
            .map(Some)
            .map_err(|_| anyhow::anyhow!("{var} is not valid UTF-8")),
    }
}

fn required(lookup: Lookup<'_>, var: &str) -> anyhow::Result<String> {
    read(lookup, var)?
        .ok_or_else(|| anyhow::anyhow!("{var} is required when {EXPORTS_VAR} is true"))
}

/// Digits only (no sign, space or separator); `range` of `None` accepts any `u64`.
fn number(
    lookup: Lookup<'_>,
    var: &str,
    default: u64,
    range: Option<std::ops::RangeInclusive<u64>>,
) -> anyhow::Result<u64> {
    let Some(raw) = read(lookup, var)? else {
        return Ok(default);
    };
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("{var} must be digits only");
    }
    let n: u64 = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("{var} is out of range"))?;
    if let Some(r) = range {
        if !r.contains(&n) {
            anyhow::bail!("{var} must be in {}..={}", r.start(), r.end());
        }
    }
    Ok(n)
}

/// Validates the endpoint on its NORMALISED form (the `url` crate's, the one the client will use: decimal, hex and octal IPv4 spellings,
/// percent-encoded and full-width dots are all resolved before the decision) and returns that form without a trailing `/`. `https` takes
/// any host; `http` only an in-cluster address.
fn check_endpoint(endpoint: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(endpoint)
        .map_err(|e| anyhow::anyhow!("{ENDPOINT_VAR} is not a URL: {e}"))?;
    let https = match url.scheme() {
        "https" => true,
        "http" => false,
        _ => anyhow::bail!("{ENDPOINT_VAR} must start with http:// or https://"),
    };
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        anyhow::bail!("{ENDPOINT_VAR} must be scheme://host[:port]");
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{ENDPOINT_VAR} has no host"))?;
    if !https && !in_cluster_host(host) {
        anyhow::bail!("{ENDPOINT_VAR} may use http:// only for an in-cluster address (a single-label name, *.svc, *.svc.cluster.local, or a loopback or private address); use https://");
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// `host` is the normalised host text: a lowercase domain, a dotted IPv4, or a bracketed IPv6.
fn in_cluster_host(host: &str) -> bool {
    if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return v6.parse::<Ipv6Addr>().is_ok_and(v6_local);
    }
    match host.parse::<Ipv4Addr>() {
        Ok(a) => v4_local(a),
        Err(_) => {
            !host.contains('.') || host.ends_with(".svc") || host.ends_with(".svc.cluster.local")
        }
    }
}

fn v4_local(a: Ipv4Addr) -> bool {
    a.is_loopback() || a.is_private()
}

fn v6_local(a: Ipv6Addr) -> bool {
    a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00
}

impl ExportConfig {
    /// Reads the variables through `lookup`; `None` when `KUBECLAW_EXPORTS` is unset or `false`.
    pub fn from_lookup(lookup: Lookup<'_>) -> anyhow::Result<Option<ExportConfig>> {
        match read(lookup, EXPORTS_VAR)?.as_deref() {
            None | Some("false") => return Ok(None),
            Some("true") => {}
            Some(_) => anyhow::bail!("{EXPORTS_VAR} must be true or false"),
        }
        let endpoint = required(lookup, ENDPOINT_VAR)?;
        let endpoint = check_endpoint(&endpoint)?;
        let file_max_bytes = number(
            lookup,
            FILE_MAX_VAR,
            DEFAULT_FILE_MAX_BYTES,
            Some(SIZE_RANGE),
        )?;
        let task_max_bytes = number(
            lookup,
            TASK_MAX_VAR,
            DEFAULT_TASK_MAX_BYTES,
            Some(SIZE_RANGE),
        )?;
        if task_max_bytes < file_max_bytes {
            anyhow::bail!("{TASK_MAX_VAR} must be at least {FILE_MAX_VAR}");
        }
        let prefix = read(lookup, PREFIX_VAR)?.unwrap_or_else(|| DEFAULT_PREFIX.to_string());
        let prefix = prefix.trim_matches('/').to_string();
        if prefix.is_empty()
            || prefix.contains("//")
            || prefix.chars().any(char::is_control)
            || object_store::path::Path::parse(&prefix).is_err()
        {
            anyhow::bail!("{PREFIX_VAR} is malformed");
        }
        Ok(Some(ExportConfig {
            endpoint,
            region: required(lookup, REGION_VAR)?,
            bucket: required(lookup, BUCKET_VAR)?,
            prefix,
            access_key_id: required(lookup, ACCESS_KEY_VAR)?,
            secret_access_key: required(lookup, SECRET_KEY_VAR)?,
            file_max_bytes,
            task_max_bytes,
            principal_max_bytes: number(
                lookup,
                PRINCIPAL_MAX_VAR,
                DEFAULT_PRINCIPAL_MAX_BYTES,
                None,
            )?,
            total_max_bytes: number(lookup, TOTAL_MAX_VAR, DEFAULT_TOTAL_MAX_BYTES, None)?,
            retain: Duration::from_secs(number(
                lookup,
                RETAIN_VAR,
                DEFAULT_RETAIN_SECONDS,
                Some(RETAIN_RANGE),
            )?),
        }))
    }

    /// The caps a reservation checks (`0` = no limit for the last two).
    pub fn caps(&self) -> ExportCaps {
        let clamp = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        ExportCaps {
            anchor_bytes: clamp(self.task_max_bytes),
            principal_bytes: clamp(self.principal_max_bytes),
            total_bytes: clamp(self.total_max_bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: [(&str, &str); 6] = [
        (EXPORTS_VAR, "true"),
        (ENDPOINT_VAR, "https://s3.example.com"),
        (REGION_VAR, "garage"),
        (BUCKET_VAR, "b"),
        (ACCESS_KEY_VAR, "AKIAEXAMPLE"),
        (SECRET_KEY_VAR, "very-secret-value"),
    ];

    fn load(extra: &[(&str, &str)], drop: &[&str]) -> anyhow::Result<Option<ExportConfig>> {
        let mut vars: Vec<(String, String)> = REQUIRED
            .iter()
            .filter(|(k, _)| !drop.contains(k))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        for (k, v) in extra {
            vars.retain(|(n, _)| n != k);
            vars.push((k.to_string(), v.to_string()));
        }
        ExportConfig::from_lookup(&|k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.into()))
    }

    #[test]
    fn off_by_default_and_false_is_off() {
        assert!(ExportConfig::from_lookup(&|_| None).unwrap().is_none());
        assert!(load(&[(EXPORTS_VAR, "false")], &[]).unwrap().is_none());
        assert!(load(&[(EXPORTS_VAR, "")], &[]).unwrap().is_none());
        assert!(load(&[(EXPORTS_VAR, "yes")], &[])
            .unwrap_err()
            .to_string()
            .contains(EXPORTS_VAR));
    }

    #[test]
    fn on_requires_endpoint_region_bucket_and_both_keys() {
        assert!(load(&[], &[]).unwrap().is_some());
        for var in [
            ENDPOINT_VAR,
            REGION_VAR,
            BUCKET_VAR,
            ACCESS_KEY_VAR,
            SECRET_KEY_VAR,
        ] {
            let e = load(&[], &[var]).unwrap_err().to_string();
            assert!(e.contains(var), "{var}: {e}");
            let e = load(&[(var, "")], &[]).unwrap_err().to_string();
            assert!(e.contains(var), "{var} empty: {e}");
        }
    }

    #[test]
    fn defaults() {
        let c = load(&[], &[]).unwrap().unwrap();
        assert_eq!(c.prefix, "kubeclaw-exports");
        assert_eq!(
            (c.file_max_bytes, c.task_max_bytes),
            (1_073_741_824, 1_073_741_824)
        );
        assert_eq!(
            (c.principal_max_bytes, c.total_max_bytes),
            (10_737_418_240, 107_374_182_400)
        );
        assert_eq!(c.retain, Duration::from_secs(259_200));
        let caps = c.caps();
        assert_eq!(
            (caps.anchor_bytes, caps.principal_bytes, caps.total_bytes),
            (1_073_741_824, 10_737_418_240, 107_374_182_400)
        );
    }

    #[test]
    fn ranges() {
        for (var, ok, low, high) in [
            (FILE_MAX_VAR, "1048576", "1048575", "17179869185"),
            (TASK_MAX_VAR, "17179869184", "0", "17179869185"),
            (RETAIN_VAR, "3600", "3599", "7776001"),
        ] {
            assert!(load(&[(var, ok)], &[]).is_ok(), "{var}");
            for bad in [low, high, "+5000000", " 5000000", "1e7", "ten"] {
                let e = load(&[(var, bad)], &[]).unwrap_err().to_string();
                assert!(e.contains(var), "{var}={bad}: {e}");
            }
        }
        assert_eq!(
            load(&[(RETAIN_VAR, "7776000")], &[])
                .unwrap()
                .unwrap()
                .retain,
            Duration::from_secs(7_776_000)
        );
        for var in [PRINCIPAL_MAX_VAR, TOTAL_MAX_VAR] {
            assert!(load(&[(var, "0")], &[]).is_ok(), "{var} zero is no limit");
            assert!(load(&[(var, "12345")], &[]).is_ok(), "{var}");
            for bad in ["-1", "+1", "1.5", "x", " 1"] {
                assert!(
                    load(&[(var, bad)], &[])
                        .unwrap_err()
                        .to_string()
                        .contains(var),
                    "{var}={bad}"
                );
            }
        }
    }

    #[test]
    fn task_cap_at_least_the_file_cap() {
        let e = load(&[(FILE_MAX_VAR, "2097152"), (TASK_MAX_VAR, "1048576")], &[])
            .unwrap_err()
            .to_string();
        assert!(e.contains(TASK_MAX_VAR), "{e}");
        assert!(load(&[(FILE_MAX_VAR, "2097152"), (TASK_MAX_VAR, "2097152")], &[]).is_ok());
    }

    #[test]
    fn http_only_for_in_cluster_hosts() {
        for ok in [
            "http://garage:3900",
            "http://x.ns.svc.cluster.local:3900",
            "http://x.ns.svc:3900",
            "http://10.0.0.5:3900",
            "http://192.168.1.1:3900",
            "http://127.0.0.1:3900",
            "http://[::1]:3900",
            "http://[fd00::1]:3900",
            "https://s3.example.com",
            "https://s3.example.com:9000/",
            "https://8.8.8.8",
            "http://Garage:3900",
        ] {
            assert!(load(&[(ENDPOINT_VAR, ok)], &[]).is_ok(), "{ok}");
        }
        for bad in [
            "http://s3.example.com",
            "http://8.8.8.8:3900",
            "http://[2001:db8::1]:3900",
            "http://evilsvc.example.com",
            "ftp://garage",
            "garage:3900",
            "https://",
            "https://h/path",
            "https://h:notaport",
            "https://u@h",
            "http://134744072:3900",
            "http://0x08080808:3900",
            "http://010.8.8.8:3900",
            "http://s3%2eexample%2ecom:3900",
            "http://s3\u{3002}example\u{3002}com:3900",
            "http://s3.example.com.:3900",
            "http://evil.com#.svc",
            "http://[::ffff:8.8.8.8]:3900",
        ] {
            let e = load(&[(ENDPOINT_VAR, bad)], &[]).unwrap_err().to_string();
            assert!(e.contains(ENDPOINT_VAR), "{bad}: {e}");
        }
    }

    #[test]
    fn the_endpoint_is_stored_normalised_and_the_prefix_must_be_a_valid_key_path() {
        let c = load(&[(ENDPOINT_VAR, "https://S3.Example.com:9000/")], &[])
            .unwrap()
            .unwrap();
        assert_eq!(c.endpoint, "https://s3.example.com:9000");
        assert!(load(&[(PREFIX_VAR, "a/../b")], &[]).is_err());
        assert!(load(&[(PREFIX_VAR, "a/./b")], &[]).is_err());
        assert_eq!(
            load(&[(PREFIX_VAR, "/a/b/")], &[]).unwrap().unwrap().prefix,
            "a/b"
        );
    }

    #[test]
    fn the_secret_is_not_in_debug() {
        let c = load(&[], &[]).unwrap().unwrap();
        let shown = format!("{c:?} {:?}", Some(&c));
        assert!(!shown.contains("very-secret-value"), "{shown}");
        assert!(!shown.contains("AKIAEXAMPLE"), "{shown}");
        assert!(shown.contains("s3.example.com"));
    }
}
