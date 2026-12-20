//! Envoy data-plane support (N3): the generated ext_authz / access-log
//! bindings and the test harness that runs the real pinned Envoy image.
//!
//! Spec `docs/specs/2026-12-19-v2-envoy-egress.md` section 5.

/// The generated module tree. The closure refers to its own packages by
/// `super::` paths, so `xds` and `google` must be siblings of `envoy` here.
#[allow(
    clippy::all,
    clippy::pedantic,
    rustdoc::all,
    unused_qualifications,
    missing_docs
)]
pub mod api {
    pub mod envoy {
        pub mod config {
            pub mod core {
                pub mod v3 {
                    tonic::include_proto!("envoy.config.core.v3");
                }
            }
        }
        pub mod r#type {
            pub mod v3 {
                tonic::include_proto!("envoy.r#type.v3");
            }
        }
        pub mod data {
            pub mod accesslog {
                pub mod v3 {
                    tonic::include_proto!("envoy.data.accesslog.v3");
                }
            }
        }
        pub mod service {
            pub mod auth {
                pub mod v3 {
                    tonic::include_proto!("envoy.service.auth.v3");
                }
            }
            pub mod accesslog {
                pub mod v3 {
                    tonic::include_proto!("envoy.service.accesslog.v3");
                }
            }
        }
    }
    pub mod xds {
        pub mod core {
            pub mod v3 {
                tonic::include_proto!("xds.core.v3");
            }
        }
    }
    pub mod google {
        pub mod rpc {
            tonic::include_proto!("google.rpc");
        }
    }
}

pub mod als;
pub mod authz;
pub mod config;
pub mod roots;
pub mod serve;
pub mod slots;

#[cfg(feature = "test-support")]
pub mod testkit;

/// Serialises the tests that assert exact counts on the process-global `requests_total{entry="none"}` series (and
/// the ones that write to it on purpose): the registry is shared by every test of the binary.
#[cfg(test)]
pub(crate) static NONE_SERIES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::api::envoy::data::accesslog::v3::{AccessLogType, HttpAccessLogEntry};
    use super::api::envoy::service::auth::v3::CheckResponse;

    #[test]
    fn generated_types_exist() {
        let _ = CheckResponse::default();
        let mut e = HttpAccessLogEntry::default();
        // The consumer tells open, periodic and close entries apart by this field.
        let c = e.common_properties.get_or_insert_with(Default::default);
        c.access_log_type = AccessLogType::DownstreamPeriodic as i32;
        assert_eq!(c.access_log_type, AccessLogType::DownstreamPeriodic as i32);
    }
}
