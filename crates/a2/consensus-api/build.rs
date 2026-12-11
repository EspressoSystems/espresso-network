fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure().bytes(".").compile_protos(
        &[
            "proto/espresso/consensus/v1/decide_log.proto",
            "proto/espresso/consensus/v1/service_record.proto",
            "proto/espresso/consensus/v1/transactions.proto",
        ],
        &["proto"],
    )?;
    Ok(())
}
