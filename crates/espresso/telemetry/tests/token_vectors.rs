//! Tokens in their wire form, one per `alg`.
//!
//! A node and the proxy that verifies its token build this crate at different revisions. A test
//! that generates a token and parses it with the same code still passes when an `alg`, a claim or
//! the layout of the signature changes. A stored token does not.
//!
//! Each token was generated once by `UnauthenticatedToken::generate_with` with a key made for it.
//! A new form of token gets a new file, and these stay as they are.

use espresso_telemetry::{Token, UnauthenticatedToken};

const BLS_TOKEN: &str = include_str!("vectors/bls.jwt");
const BLS_KEY: &str = "BLS_VER_KEY~HsLZGkhdFLubq3JSFqeBks8eh_dHaMbtW9n6VF3AeB236nDsn54AzgNjcBwY2xRMRyYoHHHPuNFLWFZDeZaGFPbjJ93WOu8jKbaRttyOrOaxr5OPzagayB7U4yiBHXMKQhFqJlNPl2rwtYZeiomg0ogcZh5LmWUHDThGAclEawMW";

const SLH_DSA_TOKEN: &str = include_str!("vectors/slh-dsa.jwt");
const SLH_DSA_KEY: &str = "SLH_DSA_SHA2_128F_VER_KEY~cRFot2vXCgsNkyG9Fz5oZly0WKWP_066CIUuCuZHeNJQ";

#[test]
fn stored_bls_token_verifies() {
    let token = authenticate(BLS_TOKEN);
    assert_eq!(token.pubkey_str(), BLS_KEY);
    assert_names_the_vector_node(&token);
}

#[test]
fn stored_slh_dsa_token_verifies() {
    let token = authenticate(SLH_DSA_TOKEN);
    assert_eq!(token.pubkey_str(), SLH_DSA_KEY);
    assert_names_the_vector_node(&token);
}

fn authenticate(stored: &str) -> Token {
    let stored = stored.trim_end();
    let token = UnauthenticatedToken::parse(stored).expect("the stored token parses");
    assert_eq!(token.encode(), stored);
    // The tokens are older than any age a verifier allows.
    token
        .verify(u64::MAX)
        .expect("the stored token's signature verifies")
}

fn assert_names_the_vector_node(token: &Token) {
    assert_eq!(token.node_name(), Some("vector-node"));
    assert_eq!(token.company_name(), Some("vector-company"));
}
