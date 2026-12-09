fn main() -> Result<(), Box<dyn std::error::Error>> {
    // protoc is not installed on this machine; use the vendored binary.
    std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?);
    // Only the Observer client is needed: the reader never serves Hubble.
    tonic_build::configure()
        .build_client(true)
        .build_server(false)
        .compile_protos(&["proto/observer/observer.proto"], &["proto"])?;
    println!("cargo:rerun-if-changed=proto");
    Ok(())
}
