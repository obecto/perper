//! Durable keys and the JSON representation of core identities.

use std::fmt::{Debug, Display};

use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{DataType, Int64Type};
use perper_core::identity::{
    Digest, LogicalPartitionId, LogicalStreamId, ParamMap, ParamValue, PartId, Quantity,
};
use perper_core::interval::{Bound, Interval, StreamKey};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Error, Result};

/// A key that can be stored in a table without loss (spec §3.1).
///
/// The Arrow column, the JSON value and the `Ord` implementation must agree
/// on the order of keys: file statistics are written as JSON and compared as
/// keys.
pub trait DurableKey:
    StreamKey + Debug + Display + Serialize + DeserializeOwned + Send + Sync + 'static
{
    /// The Arrow type of the key column.
    fn arrow_type() -> DataType;

    /// Reads a whole key column. A null key is an error.
    fn from_array(array: &ArrayRef) -> Result<Vec<Self>>;
}

impl DurableKey for i64 {
    fn arrow_type() -> DataType {
        DataType::Int64
    }

    fn from_array(array: &ArrayRef) -> Result<Vec<Self>> {
        let keys = array
            .as_primitive_opt::<Int64Type>()
            .filter(|keys| keys.null_count() == 0)
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "the key column must be Int64 without nulls, got {} with {} nulls",
                    array.data_type(),
                    array.null_count()
                ))
            })?;
        Ok(keys.values().to_vec())
    }
}

/// `serde(with)` module for a [`Digest`] as lower-case hex.
pub(crate) mod digest_hex {
    use super::*;

    pub fn serialize<S: Serializer>(digest: &Digest, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(digest)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Digest, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_digest(&text).ok_or_else(|| D::Error::custom(format!("`{text}` is not a digest")))
    }
}

/// `serde(with)` module for a [`Digest`] that may be absent.
pub(crate) mod optional_digest_hex {
    use super::*;

    pub fn serialize<S: Serializer>(
        digest: &Option<Digest>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        digest
            .map(|digest| digest.to_string())
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Digest>, D::Error> {
        let text = Option::<String>::deserialize(deserializer)?;
        text.map(|text| {
            parse_digest(&text).ok_or_else(|| D::Error::custom(format!("`{text}` is not a digest")))
        })
        .transpose()
    }
}

/// `serde(with)` module for a [`LogicalStreamId`].
pub(crate) mod stream_hex {
    use super::*;

    pub fn serialize<S: Serializer>(
        id: &LogicalStreamId,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        digest_hex::serialize(&id.0, serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<LogicalStreamId, D::Error> {
        digest_hex::deserialize(deserializer).map(LogicalStreamId)
    }
}

/// `serde(with)` module for a [`PartId`].
pub(crate) mod part_hex {
    use super::*;

    pub fn serialize<S: Serializer>(id: &PartId, serializer: S) -> Result<S::Ok, S::Error> {
        digest_hex::serialize(&id.0, serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PartId, D::Error> {
        digest_hex::deserialize(deserializer).map(PartId)
    }
}

/// `serde(with)` module for a [`LogicalPartitionId`].
pub(crate) mod partition_text {
    use super::*;

    pub fn serialize<S: Serializer>(
        id: &LogicalPartitionId,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        id.0.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<LogicalPartitionId, D::Error> {
        String::deserialize(deserializer).map(LogicalPartitionId)
    }
}

/// Parses 64 lower-case hex digits.
pub fn parse_digest(text: &str) -> Option<Digest> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut bytes = [0_u8; 32];
    for (byte, digits) in bytes.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
    }
    Some(Digest::from_bytes(bytes))
}

#[derive(Serialize, Deserialize)]
struct BoundJson<K> {
    key: K,
    included: bool,
}

impl<K: DurableKey> From<&Bound<K>> for BoundJson<K> {
    fn from(bound: &Bound<K>) -> Self {
        Self {
            key: bound.key().clone(),
            included: bound.is_included(),
        }
    }
}

impl<K> From<BoundJson<K>> for Bound<K> {
    fn from(json: BoundJson<K>) -> Self {
        if json.included {
            Self::Included(json.key)
        } else {
            Self::Excluded(json.key)
        }
    }
}

/// `serde(with)` module for a [`Bound`].
pub(crate) mod bound_json {
    use super::*;

    pub fn serialize<K: DurableKey, S: Serializer>(
        bound: &Bound<K>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        BoundJson::from(bound).serialize(serializer)
    }

    pub fn deserialize<'de, K: DurableKey, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Bound<K>, D::Error> {
        BoundJson::deserialize(deserializer).map(Bound::from)
    }
}

#[derive(Serialize, Deserialize)]
struct IntervalJson<K> {
    lower: BoundJson<K>,
    upper: BoundJson<K>,
}

impl<K: DurableKey> From<&Interval<K>> for IntervalJson<K> {
    fn from(interval: &Interval<K>) -> Self {
        Self {
            lower: interval.lower().into(),
            upper: interval.upper().into(),
        }
    }
}

impl<K: DurableKey> TryFrom<IntervalJson<K>> for Interval<K> {
    type Error = String;

    fn try_from(json: IntervalJson<K>) -> Result<Self, String> {
        Interval::new(json.lower.into(), json.upper.into()).map_err(|error| error.to_string())
    }
}

/// `serde(with)` module for an [`Interval`] with its exact bounds.
pub(crate) mod interval_json {
    use super::*;

    pub fn serialize<K: DurableKey, S: Serializer>(
        interval: &Interval<K>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        IntervalJson::from(interval).serialize(serializer)
    }

    pub fn deserialize<'de, K: DurableKey, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Interval<K>, D::Error> {
        IntervalJson::deserialize(deserializer)?
            .try_into()
            .map_err(D::Error::custom)
    }
}

/// `serde(with)` module for a list of intervals.
pub(crate) mod intervals_json {
    use super::*;

    pub fn serialize<K: DurableKey, S: Serializer>(
        intervals: &[Interval<K>],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(intervals.iter().map(IntervalJson::from))
    }

    pub fn deserialize<'de, K: DurableKey, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Interval<K>>, D::Error> {
        Vec::<IntervalJson<K>>::deserialize(deserializer)?
            .into_iter()
            .map(|json| json.try_into().map_err(D::Error::custom))
            .collect()
    }
}

/// A parameter value with an explicit type tag, so that `1`, `1.0` and `"1"`
/// stay three different values. Integers and floats are text, because JSON
/// numbers do not carry every 64-bit value or NaN.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum ParamJson {
    Null,
    Bool(bool),
    Int(String),
    /// The shortest decimal text that reads back to the same number.
    Float(String),
    String(String),
    Bytes(String),
    List(Vec<ParamJson>),
    Map(std::collections::BTreeMap<String, ParamJson>),
    Quantity {
        mantissa: String,
        exponent: i32,
        unit: String,
    },
}

impl From<&ParamValue> for ParamJson {
    fn from(value: &ParamValue) -> Self {
        match value {
            ParamValue::Null => Self::Null,
            ParamValue::Bool(value) => Self::Bool(*value),
            ParamValue::Int64(value) => Self::Int(value.to_string()),
            ParamValue::UInt64(value) => Self::Int(value.to_string()),
            ParamValue::Float64(value) => Self::Float(format!("{value:?}")),
            ParamValue::String(value) => Self::String(value.clone()),
            ParamValue::Bytes(value) => Self::Bytes(base64_encode(value)),
            ParamValue::List(items) => Self::List(items.iter().map(Self::from).collect()),
            ParamValue::Map(entries) => Self::Map(params_to_json(entries)),
            ParamValue::Quantity(quantity) => Self::Quantity {
                mantissa: quantity.mantissa().to_string(),
                exponent: quantity.exponent(),
                unit: quantity.unit().to_owned(),
            },
        }
    }
}

impl TryFrom<ParamJson> for ParamValue {
    type Error = String;

    fn try_from(json: ParamJson) -> Result<Self, String> {
        Ok(match json {
            ParamJson::Null => Self::Null,
            ParamJson::Bool(value) => Self::Bool(value),
            ParamJson::Int(text) => match text.parse::<i64>() {
                Ok(value) => Self::Int64(value),
                Err(_) => Self::UInt64(parse(&text)?),
            },
            ParamJson::Float(text) => Self::Float64(parse(&text)?),
            ParamJson::String(value) => Self::String(value),
            ParamJson::Bytes(text) => Self::Bytes(base64_decode(&text)?),
            ParamJson::List(items) => Self::List(
                items
                    .into_iter()
                    .map(Self::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            ParamJson::Map(entries) => Self::Map(params_from_json(entries)?),
            ParamJson::Quantity {
                mantissa,
                exponent,
                unit,
            } => Self::Quantity(Quantity::new(parse(&mantissa)?, exponent, unit)),
        })
    }
}

fn parse<T: std::str::FromStr>(text: &str) -> Result<T, String> {
    text.parse()
        .map_err(|_| format!("`{text}` is not a number of the declared type"))
}

fn params_to_json(params: &ParamMap) -> std::collections::BTreeMap<String, ParamJson> {
    params
        .iter()
        .map(|(name, value)| (name.clone(), value.into()))
        .collect()
}

fn params_from_json(
    params: std::collections::BTreeMap<String, ParamJson>,
) -> Result<ParamMap, String> {
    params
        .into_iter()
        .map(|(name, value)| Ok((name, value.try_into()?)))
        .collect()
}

/// `serde(with)` module for a typed [`ParamMap`].
pub(crate) mod params_json {
    use super::*;

    pub fn serialize<S: Serializer>(params: &ParamMap, serializer: S) -> Result<S::Ok, S::Error> {
        params_to_json(params).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ParamMap, D::Error> {
        params_from_json(Deserialize::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Holder {
        #[serde(with = "params_json")]
        params: ParamMap,
    }

    #[test]
    fn typed_parameters_survive_json() {
        let values = [
            ParamValue::Null,
            ParamValue::Bool(true),
            ParamValue::Int64(i64::MIN),
            ParamValue::UInt64(u64::MAX),
            ParamValue::Float64(f64::NAN),
            ParamValue::Float64(f64::NEG_INFINITY),
            ParamValue::Float64(0.1 + 0.2),
            ParamValue::Float64(1.0),
            ParamValue::String("1".into()),
            ParamValue::Bytes(vec![0, 255, 7]),
            ParamValue::List(vec![ParamValue::Int64(1), ParamValue::Float64(1.0)]),
            ParamValue::Map(ParamMap::from([("a".into(), ParamValue::Int64(1))])),
            ParamValue::Quantity(Quantity::new(15, -1, "ms")),
        ];
        let params: ParamMap = values
            .into_iter()
            .enumerate()
            .map(|(index, value)| (format!("p{index}"), value))
            .collect();
        let json = serde_json::to_string(&Holder {
            params: params.clone(),
        })
        .unwrap();
        let back: Holder = serde_json::from_str(&json).unwrap();
        assert_eq!(params.len(), back.params.len());
        for (name, value) in &params {
            assert!(value.canonical_eq(&back.params[name]), "{name}");
        }
    }

    #[test]
    fn digest_text_is_strict() {
        let digest = Digest::from_bytes([0xab; 32]);
        assert_eq!(parse_digest(&digest.to_string()), Some(digest));
        assert_eq!(parse_digest(&digest.to_string().to_uppercase()), None);
        assert_eq!(parse_digest("ab"), None);
    }
}
