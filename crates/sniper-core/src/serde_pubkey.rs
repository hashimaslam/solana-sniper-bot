//! Serialize `Pubkey`s as base58 strings instead of 32-number arrays, so
//! JSON state files are readable and hand-editable.
//!
//! Deserialization also accepts the array form, so files written before
//! this change still load.

use serde::{de, Deserialize, Deserializer, Serializer};
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;

#[derive(Deserialize)]
#[serde(untagged)]
enum Repr {
    Str(String),
    Bytes([u8; 32]),
}

fn from_repr<E: de::Error>(r: Repr) -> Result<Pubkey, E> {
    match r {
        Repr::Str(s) => Pubkey::from_str(&s).map_err(|e| E::custom(format!("bad pubkey {:?}: {}", s, e))),
        Repr::Bytes(b) => Ok(Pubkey::new_from_array(b)),
    }
}

pub fn serialize<S: Serializer>(k: &Pubkey, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&k.to_string())
}

pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Pubkey, D::Error> {
    from_repr(Repr::deserialize(d)?)
}

/// Same, for `Option<Pubkey>`.
pub mod option {
    use super::*;

    pub fn serialize<S: Serializer>(k: &Option<Pubkey>, s: S) -> Result<S::Ok, S::Error> {
        match k {
            Some(k) => s.serialize_some(&k.to_string()),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Pubkey>, D::Error> {
        Option::<Repr>::deserialize(d)?.map(from_repr).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct T {
        #[serde(with = "crate::serde_pubkey")]
        k: Pubkey,
        #[serde(with = "crate::serde_pubkey::option", default)]
        o: Option<Pubkey>,
    }

    #[test]
    fn string_round_trip_and_legacy_arrays() {
        let t = T { k: Pubkey::new_unique(), o: Some(Pubkey::new_unique()) };
        let j = serde_json::to_string(&t).unwrap();
        assert!(j.contains(&t.k.to_string()), "{}", j);
        assert_eq!(serde_json::from_str::<T>(&j).unwrap(), t);

        let legacy = format!("{{\"k\":{:?},\"o\":null}}", t.k.to_bytes().to_vec());
        let back: T = serde_json::from_str(&legacy).unwrap();
        assert_eq!(back.k, t.k);
        assert_eq!(back.o, None);

        // Missing optional field uses the default.
        let back: T = serde_json::from_str(&format!("{{\"k\":\"{}\"}}", t.k)).unwrap();
        assert_eq!(back.o, None);

        assert!(serde_json::from_str::<T>("{\"k\":\"not-a-key\"}").is_err());
    }
}
