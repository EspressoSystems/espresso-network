// The signing upgrade keeps the 0.7 application types, except the header.
pub use super::v0_7::*;

pub const VERSION: vbs::version::Version = versions::SLH_DSA_VERSION;

mod header;
pub use header::Header;
