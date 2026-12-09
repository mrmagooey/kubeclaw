//! Which Hubble flows are egress events (plan ruling R4) and the destination they name.
//!
//! Kept: `verdict == DROPPED`, `traffic_direction == EGRESS`, `drop_reason_desc == POLICY_DENIED`, the source endpoint in the
//! KubeClaw namespace with a pod name, and an L4 TCP or UDP destination port with an IP destination. Everything else is ignored
//! and counted under the [`Ignore`] word. (`POLICY_DENY`, an explicit deny rule, and `AUTH_REQUIRED` exist in the 1.20 enum under
//! other names than POLICY_DENIED and are not used by KubeClaw's NetworkPolicies, so they are not kept.)

use crate::hubble::proto::flow::{layer4::Protocol, DropReason, Flow, TrafficDirection, Verdict};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A policy-denied egress attempt of one pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    /// The source pod's name (the namespace is the reader's own).
    pub pod: String,
    /// `ip:port`, an IPv6 address bracketed.
    pub dest: String,
    /// When Hubble saw it (the flow's own time, else now).
    pub at: SystemTime,
}

/// Why a flow is not an event; the word is the `kind` label of `kubeclaw_flow_reader_flows_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ignore {
    NotDropped,
    NotPolicyDenied,
    NotEgress,
    OtherNamespace,
    NoPod,
    NonL4,
}

impl Ignore {
    pub fn as_str(self) -> &'static str {
        match self {
            Ignore::NotDropped => "not_dropped",
            Ignore::NotPolicyDenied => "not_policy_denied",
            Ignore::NotEgress => "not_egress",
            Ignore::OtherNamespace => "other_namespace",
            Ignore::NoPod => "no_pod",
            Ignore::NonL4 => "non_l4",
        }
    }
}

/// `ip:port` with an IPv6 address bracketed (as `kubeclaw_broker::egress_report::host_port`).
pub fn format_dest(ip: &str, port: u16) -> String {
    if ip.contains(':') && !ip.starts_with('[') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    }
}

fn dest_port(flow: &Flow) -> Option<u16> {
    let port = match flow.l4.as_ref()?.protocol.as_ref()? {
        Protocol::Tcp(t) => t.destination_port,
        Protocol::Udp(u) => u.destination_port,
        _ => return None,
    };
    u16::try_from(port).ok().filter(|p| *p != 0)
}

/// Latest instant accepted from a flow (year 9999); anything beyond it, or before the epoch, is a malformed time.
const MAX_FLOW_SECONDS: i64 = 253_402_300_799;

fn flow_time(flow: &Flow) -> SystemTime {
    match flow.time.as_ref() {
        Some(t) if t.seconds > 0 && t.seconds <= MAX_FLOW_SECONDS => UNIX_EPOCH
            .checked_add(Duration::new(
                t.seconds as u64,
                t.nanos.clamp(0, 999_999_999) as u32,
            ))
            .unwrap_or_else(SystemTime::now),
        _ => SystemTime::now(),
    }
}

/// The event `flow` stands for, or why it is not one.
pub fn select(flow: &Flow, namespace: &str) -> Result<Denied, Ignore> {
    if flow.verdict() != Verdict::Dropped {
        return Err(Ignore::NotDropped);
    }
    if flow.drop_reason_desc() != DropReason::PolicyDenied {
        return Err(Ignore::NotPolicyDenied);
    }
    if flow.traffic_direction() != TrafficDirection::Egress {
        return Err(Ignore::NotEgress);
    }
    let src = flow.source.as_ref();
    if src.is_none_or(|s| s.namespace != namespace) {
        return Err(Ignore::OtherNamespace);
    }
    let pod = src.map(|s| s.pod_name.as_str()).unwrap_or_default();
    if pod.is_empty() {
        return Err(Ignore::NoPod);
    }
    let ip = flow
        .ip
        .as_ref()
        .map(|i| i.destination.as_str())
        .unwrap_or_default();
    let (Some(port), false) = (dest_port(flow), ip.is_empty()) else {
        return Err(Ignore::NonL4);
    };
    Ok(Denied {
        pod: pod.to_string(),
        dest: format_dest(ip, port),
        at: flow_time(flow),
    })
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::hubble::proto::flow::{Endpoint, Ip, Layer4, Tcp, Udp};

    /// A policy-dropped TCP egress flow from `ns/pod` to `ip:port`.
    pub fn dropped(ns: &str, pod: &str, ip: &str, port: u32) -> Flow {
        Flow {
            verdict: Verdict::Dropped as i32,
            drop_reason_desc: DropReason::PolicyDenied as i32,
            traffic_direction: TrafficDirection::Egress as i32,
            source: Some(Endpoint {
                namespace: ns.into(),
                pod_name: pod.into(),
                ..Default::default()
            }),
            ip: Some(Ip {
                destination: ip.into(),
                ..Default::default()
            }),
            l4: Some(Layer4 {
                protocol: Some(Protocol::Tcp(Tcp {
                    destination_port: port,
                    ..Default::default()
                })),
            }),
            time: Some(prost_types::Timestamp {
                seconds: 1_800_000_000,
                nanos: 5,
            }),
            ..Default::default()
        }
    }

    pub fn udp(mut f: Flow, port: u32) -> Flow {
        f.l4 = Some(Layer4 {
            protocol: Some(Protocol::Udp(Udp {
                destination_port: port,
                ..Default::default()
            })),
        });
        f
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn selects_only_policy_dropped_egress_from_the_namespace() {
        let f = dropped("kubeclaw", "tool-abc-x1", "10.96.0.12", 9003);
        let d = select(&f, "kubeclaw").unwrap();
        assert_eq!(d.pod, "tool-abc-x1");
        assert_eq!(d.dest, "10.96.0.12:9003");
        assert_eq!(d.at, UNIX_EPOCH + Duration::new(1_800_000_000, 5));
        // UDP counts too.
        assert_eq!(
            select(&udp(f, 53), "kubeclaw").unwrap().dest,
            "10.96.0.12:53"
        );
    }

    #[test]
    fn ignores_forwarded_ingress_other_namespaces_and_non_l4() {
        let base = dropped("kubeclaw", "p", "10.0.0.1", 80);
        let mut f = base.clone();
        f.verdict = Verdict::Forwarded as i32;
        assert_eq!(select(&f, "kubeclaw"), Err(Ignore::NotDropped));
        let mut f = base.clone();
        f.drop_reason_desc = DropReason::CtMapInsertionFailed as i32;
        assert_eq!(select(&f, "kubeclaw"), Err(Ignore::NotPolicyDenied));
        let mut f = base.clone();
        f.traffic_direction = TrafficDirection::Ingress as i32;
        assert_eq!(select(&f, "kubeclaw"), Err(Ignore::NotEgress));
        assert_eq!(select(&base, "other"), Err(Ignore::OtherNamespace));
        let mut f = base.clone();
        f.source = None;
        assert_eq!(select(&f, "kubeclaw"), Err(Ignore::OtherNamespace));
        let mut f = base.clone();
        f.source.as_mut().unwrap().pod_name.clear();
        assert_eq!(select(&f, "kubeclaw"), Err(Ignore::NoPod));
        let mut f = base.clone();
        f.l4 = None;
        assert_eq!(select(&f, "kubeclaw"), Err(Ignore::NonL4));
        let mut f = base.clone();
        f.l4 = Some(Default::default());
        assert_eq!(select(&f, "kubeclaw"), Err(Ignore::NonL4));
        assert_eq!(
            select(&dropped("kubeclaw", "p", "10.0.0.1", 0), "kubeclaw"),
            Err(Ignore::NonL4)
        );
        assert_eq!(
            select(&dropped("kubeclaw", "p", "10.0.0.1", 70_000), "kubeclaw"),
            Err(Ignore::NonL4)
        );
        assert_eq!(
            select(&dropped("kubeclaw", "p", "", 80), "kubeclaw"),
            Err(Ignore::NonL4)
        );
    }

    #[test]
    fn a_malformed_flow_time_falls_back_to_now() {
        let before = SystemTime::now();
        for seconds in [i64::MAX, i64::MIN, -1, 0, MAX_FLOW_SECONDS + 1] {
            let mut f = dropped("kubeclaw", "p", "10.0.0.1", 80);
            f.time = Some(prost_types::Timestamp {
                seconds,
                nanos: i32::MAX,
            });
            let at = select(&f, "kubeclaw").unwrap().at;
            assert!(
                at >= before && at <= SystemTime::now() + Duration::from_secs(1),
                "{seconds}"
            );
            // And the posted form never panics.
            let _ = crate::post::rfc3339(at);
        }
    }

    #[test]
    fn dest_formats_ipv4_and_bracketed_ipv6() {
        assert_eq!(format_dest("192.0.2.7", 443), "192.0.2.7:443");
        assert_eq!(format_dest("2001:db8::1", 443), "[2001:db8::1]:443");
        assert_eq!(format_dest("[2001:db8::1]", 443), "[2001:db8::1]:443");
        let d = select(&dropped("kubeclaw", "p", "fd00::5", 8443), "kubeclaw").unwrap();
        assert_eq!(d.dest, "[fd00::5]:8443");
    }
}
