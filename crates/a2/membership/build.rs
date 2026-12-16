fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure()
        .bytes(".")
        .build_client(false)
        .build_server(false)
        .compile_protos(
            &["proto/espresso/membership/v1/membership.proto"],
            &["proto"],
        )?;
    Ok(())
}
