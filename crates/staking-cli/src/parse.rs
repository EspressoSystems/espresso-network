use std::{ffi::OsStr, fmt::Display, str::FromStr};

use clap::{builder::TypedValueParser, error::ErrorKind};
use derive_more::{Add, From};
use hotshot_types::{
    light_client::StateSignKey,
    signature_key::{BLSPrivKey, BLSPubKey},
    slh_dsa::SlhDsaPrivKey,
    x25519,
};
use rust_decimal::{Decimal, prelude::ToPrimitive as _};
use tagged_base64::{TaggedBase64, Tb64Error};
use thiserror::Error;

pub fn parse_bls_priv_key(s: &str) -> Result<BLSPrivKey, Tb64Error> {
    TaggedBase64::parse(s)?.try_into()
}

pub fn parse_bls_pub_key(s: &str) -> Result<BLSPubKey, Tb64Error> {
    TaggedBase64::parse(s)?.try_into()
}

pub fn parse_state_priv_key(s: &str) -> Result<StateSignKey, Tb64Error> {
    TaggedBase64::parse(s)?.try_into()
}

pub fn parse_x25519_key(s: &str) -> Result<x25519::PublicKey, String> {
    TaggedBase64::parse(s)
        .map_err(|e| e.to_string())
        .and_then(|tb| x25519::PublicKey::try_from(tb).map_err(|e| e.to_string()))
}

pub fn parse_x25519_priv_key(s: &str) -> Result<x25519::SecretKey, Tb64Error> {
    TaggedBase64::parse(s)?.try_into()
}

/// Parses `--slh-dsa-private-key` without quoting a rejected value: clap's own error for a value
/// parser repeats the value, and this one is a secret.
#[derive(Clone, Copy, Debug)]
pub struct SlhDsaPrivKeyParser;

impl TypedValueParser for SlhDsaPrivKeyParser {
    type Value = SlhDsaPrivKey;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<SlhDsaPrivKey, clap::Error> {
        let parsed = value
            .to_str()
            .ok_or_else(|| "not UTF-8".to_string())
            .and_then(parse_slh_dsa_priv_key);
        parsed.map_err(|reason| {
            let arg = arg.map_or_else(|| "the SLH-DSA private key".to_string(), |a| a.to_string());
            clap::Error::raw(
                ErrorKind::ValueValidation,
                format!("invalid value for '{arg}': {reason}\n"),
            )
            .with_cmd(cmd)
        })
    }
}

/// Parse an SLH-DSA secret key in the tagged base64 form `espresso-node` reads from
/// `ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY`.
fn parse_slh_dsa_priv_key(s: &str) -> Result<SlhDsaPrivKey, String> {
    let tb64 = TaggedBase64::parse(s).map_err(|e| e.to_string())?;
    SlhDsaPrivKey::try_from(&tb64).map_err(|e| e.to_string())
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Add)]
pub struct Commission(u16);

impl Commission {
    pub fn to_evm(self) -> u16 {
        self.0
    }
}

impl FromStr for Commission {
    type Err = ParseCommissionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_commission(s)
    }
}

impl TryFrom<&str> for Commission {
    type Error = ParseCommissionError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl TryFrom<u16> for Commission {
    type Error = ParseCommissionError;

    fn try_from(s: u16) -> Result<Self, Self::Error> {
        if s > 10000 {
            return Err("Commission must be between 0 (0.00%) and 100 (100.00%)"
                .to_string()
                .into());
        }
        Ok(Commission(s))
    }
}

impl TryFrom<u64> for Commission {
    type Error = ParseCommissionError;

    fn try_from(s: u64) -> Result<Self, Self::Error> {
        if s > 10000 {
            return Err("Commission must be between 0 (0.00%) and 100 (100.00%)"
                .to_string()
                .into());
        }
        Ok(Commission(s as u16))
    }
}

impl Display for Commission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.2} %", Decimal::from(self.0) / Decimal::new(100, 0))
    }
}

#[derive(Clone, Debug, From, Error)]
#[error("failed to parse ByteSize. {msg}")]
pub struct ParseCommissionError {
    msg: String,
}

/// Parse a percentage string into a `Percentage` type.
pub fn parse_commission(s: &str) -> Result<Commission, ParseCommissionError> {
    // strip trailing whitespace and percentage sign
    let s = s.trim().trim_end_matches("%").trim();
    let dec = Decimal::from_str(s).map_err(|e| ParseCommissionError { msg: e.to_string() })?;
    if dec != dec.round_dp(2) {
        return Err(
            "Commission must be in percent with at most 2 decimal places"
                .to_string()
                .into(),
        );
    }
    let hundred = Decimal::new(100, 0);
    if dec < Decimal::ZERO || dec > hundred {
        return Err(
            format!("Commission must be between 0 (0.00%) and 100 (100.00%), got {dec}")
                .to_string()
                .into(),
        );
    }
    Ok(Commission(
        dec.checked_mul(hundred)
            .expect("multiplication succeeds")
            .to_u16()
            .expect("conversion to u64 succeeds"),
    ))
}

#[cfg(test)]
mod test {
    use super::*;
    #[test]
    fn test_commission_display() {
        let cases = [
            (0, "0.00 %"),
            (1, "0.01 %"),
            (100, "1.00 %"),
            (200, "2.00 %"),
            (1234, "12.34 %"),
            (10000, "100.00 %"),
        ];
        for (input, expected) in cases {
            let commission = Commission(input);
            assert_eq!(commission.to_string(), expected);
            let parsed = parse_commission(expected).unwrap();
            assert_eq!(parsed, commission);
        }
    }

    #[test]
    fn test_parse_commission() {
        let cases = [
            ("0", 0),
            ("0.0", 0),
            ("0.00", 0),
            ("0.000", 0),
            ("0.01", 1),
            ("1", 100),
            ("2", 200),
            ("1.000000", 100),
            ("1.2", 120),
            ("12.34", 1234),
            ("12.34%", 1234),
            ("12.34% ", 1234),
            ("12.34 % ", 1234),
            ("100", 10000),
            ("100.0", 10000),
            ("100.00", 10000),
            ("100.000", 10000),
        ];
        for (input, expected) in cases {
            let parsed = parse_commission(input).unwrap().to_evm();
            assert_eq!(
                parsed, expected,
                "input: {input}, parsed: {parsed} != expected {expected}"
            );
        }

        let failure_cases = [
            "-1", "-0.001", "0.123", "0.1234", "99.999", ".001", "100.01", "100.1", "1000", "fooo",
            "0.0.",
        ];
        for input in failure_cases {
            assert!(
                parse_commission(input).is_err(),
                "input: {input} did not fail"
            );
        }
    }

    #[test]
    fn commission_parse_accepts_what_parse_commission_accepts() {
        let accepted = [
            "12.34", "0", "100", "12.34%", " 5 %", "0.0", "0.000", "0.01", "1.2", "1.000000",
            "12.34% ", "12.34 % ", "100.00", "100.000", "100%", "0.01 %",
        ];
        for s in accepted {
            let via_function = parse_commission(s).expect("parse_commission accepts it");
            let via_try_from = Commission::try_from(s).expect("try_from accepts it");
            let via_parse = s.parse::<Commission>().expect("parse accepts it");
            assert_eq!(via_parse, via_function, "input {s:?}");
            assert_eq!(via_parse, via_try_from, "input {s:?}");
        }
    }

    #[test]
    fn commission_display_parses_back_to_itself() {
        for evm in 0..=10000u16 {
            let commission = Commission::try_from(evm).expect("in range");
            let parsed = commission
                .to_string()
                .parse::<Commission>()
                .expect("displayed commission parses");
            assert_eq!(parsed, commission, "displayed as {commission}");
        }
    }

    #[test]
    fn commission_parse_rejects_what_parse_commission_rejects() {
        let rejected = [
            "100.01", "1.234", "-1", "abc", "", "%", "0.123", "99.999", "1000", "0.0.", "-0.01",
            "1 2",
        ];
        for s in rejected {
            let via_function: Result<Commission, ParseCommissionError> = parse_commission(s);
            let via_try_from: Result<Commission, ParseCommissionError> = Commission::try_from(s);
            let via_parse: Result<Commission, ParseCommissionError> = s.parse();
            let (Err(function_err), Err(try_from_err), Err(parse_err)) =
                (via_function, via_try_from, via_parse)
            else {
                panic!("{s:?} must be rejected by parse_commission, try_from and parse");
            };
            assert_eq!(
                parse_err.to_string(),
                function_err.to_string(),
                "input {s:?}"
            );
            assert_eq!(
                parse_err.to_string(),
                try_from_err.to_string(),
                "input {s:?}"
            );
        }
    }
}
