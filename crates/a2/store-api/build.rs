fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure().bytes(".").compile_protos(
        &[
            "proto/espresso/store/v1/store.proto",
            "proto/espresso/store/v1/stored.proto",
        ],
        &["proto"],
    )?;
    Ok(())
}
