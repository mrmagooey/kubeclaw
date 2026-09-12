fn main() -> Result<(), Box<dyn std::error::Error>> {
    // protoc is not installed on this machine; use the vendored binary.
    std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?);
    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(
            &["proto/kubeclaw/channel/v1/channel.proto"],
            &["proto"],
        )?;
    Ok(())
}
