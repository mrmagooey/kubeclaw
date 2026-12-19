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
                "envoy/service/auth/v3/external_auth.proto",
                "envoy/service/accesslog/v3/als.proto",
            ],
            &["proto"],
        )?;
    println!("cargo:rerun-if-changed=proto");
    Ok(())
}
