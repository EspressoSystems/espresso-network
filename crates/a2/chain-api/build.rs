fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure().bytes(".").compile_protos(
        &[
            "proto/espresso/chain/v1/chain.proto",
            "proto/espresso/chain/v1/discovery.proto",
        ],
        &["proto"],
    )?;
    Ok(())
}
