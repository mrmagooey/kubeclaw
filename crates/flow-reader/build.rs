fn main() -> Result<(), Box<dyn std::error::Error>> {
    // protoc is not installed on this machine; use the vendored binary.
    std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?);
    // The reader only uses the client; the server side exists for the tests' fake Hubble.
    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&["proto/observer/observer.proto"], &["proto"])?;
    println!("cargo:rerun-if-changed=proto");
    Ok(())
}
