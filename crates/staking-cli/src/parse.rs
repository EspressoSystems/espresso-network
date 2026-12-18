use std::{ffi::OsStr, fmt::Display, marker::PhantomData, str::FromStr as _};

use clap::{builder::TypedValueParser, error::ErrorKind};
use derive_more::{Add, From};
use hotshot_types::{
    light_client::StateSignKey,
    signature_key::{BLSPrivKey, BLSPubKey},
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

/// Parses a secret key flag without quoting a rejected value: clap's own error for a value parser
/// repeats the value, and this one is a secret.
pub struct SecretKeyParser<K> {
    what: &'static str,
    _key: PhantomData<fn() -> K>,
}

impl<K> SecretKeyParser<K> {
    /// `what` names the key in an error when clap gives no argument name.
    pub const fn new(what: &'static str) -> Self {
        Self {
            what,
            _key: PhantomData,
        }
    }
}

impl<K> Clone for SecretKeyParser<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for SecretKeyParser<K> {}

impl<K> TypedValueParser for SecretKeyParser<K>
where
    K: for<'a> TryFrom<&'a TaggedBase64> + Clone + Send + Sync + 'static,
    for<'a> <K as TryFrom<&'a TaggedBase64>>::Error: Display,
{
    type Value = K;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<K, clap::Error> {
        let parsed = value
            .to_str()
            .ok_or_else(|| "not UTF-8".to_string())
            .and_then(|s| {
                let tb64 = TaggedBase64::parse(s).map_err(|e| e.to_string())?;
                K::try_from(&tb64).map_err(|e| e.to_string())
            });
        parsed.map_err(|reason| {
            let arg = arg.map_or_else(|| self.what.to_string(), |a| a.to_string());
            clap::Error::raw(
                ErrorKind::ValueValidation,
                format!("invalid value for '{arg}': {reason}\n"),
            )
            .with_cmd(cmd)
        })
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Add)]
pub struct Commission(u16);

impl Commission {
    pub fn to_evm(self) -> u16 {
        self.0
    }
}

impl TryFrom<&str> for Commission {
    type Error = ParseCommissionError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        parse_commission(s)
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
}
