fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(
            &[
                "../proto/node/v1/node.proto",
                "../proto/registry/v1/registry.proto",
            ],
            &["../proto"],
        )?;
    Ok(())
}
