fn main() -> Result<(), Box<dyn std::error::Error>> {
    // protoc is not installed on this machine; use the vendored binary.
    std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?);
    let mut config = tonic_build::Config::new();
    // The Envoy proto comments carry indented YAML that rustdoc would run as doctests.
    config.disable_comments(["."]);
    // Server code only: the broker serves ext_authz and the access-log service
    // to Envoy; it never calls Envoy.
    tonic_build::configure()
        .build_client(false)
        .build_server(true)
        .compile_protos_with_config(
            config,
            &[
                // Relative to the crate dir (not to the include dir): tonic-build prints `rerun-if-changed` for each path as
                // given, and a path that does not exist makes cargo rerun this script (and rebuild the broker and every
                // dependent) on EVERY build.
                "proto/envoy/service/auth/v3/external_auth.proto",
                "proto/envoy/service/accesslog/v3/als.proto",
            ],
            &["proto"],
        )?;
    println!("cargo:rerun-if-changed=proto");
    Ok(())
}
