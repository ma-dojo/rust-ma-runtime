//! DAG-JSON ↔ IPLD conversion, matching Kubo's `dag-json` codec.
//!
//! The runtime's document types encode IPLD links as `{"/": "<cid>"}` maps and
//! go through `serde_json` before reaching the content store. The embedded node
//! keeps that exact path: `serde_json::Value` is converted to [`Ipld`] using
//! the DAG-JSON conventions Kubo applies on `dag/put` (`input-codec=dag-json`),
//! then encoded as canonical `dag-cbor`. Reading reverses it so `dag_get`
//! yields the same `dag-json` shape Kubo's `dag/get` returns.

use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine as _;
use cid::Cid;
use ipld_core::ipld::Ipld;
use serde_json::{Map, Value};

/// Convert `serde_json::Value` into [`Ipld`] using DAG-JSON conventions.
///
/// * `{"/": "<cid>"}` → [`Ipld::Link`]
/// * `{"/": {"bytes": "<base64>"}}` → [`Ipld::Bytes`]
/// * every other object → [`Ipld::Map`]
pub fn json_to_ipld(value: Value) -> Result<Ipld> {
    match value {
        Value::Null => Ok(Ipld::Null),
        Value::Bool(flag) => Ok(Ipld::Bool(flag)),
        Value::Number(number) => number_to_ipld(&number),
        Value::String(text) => Ok(Ipld::String(text)),
        Value::Array(items) => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                list.push(json_to_ipld(item)?);
            }
            Ok(Ipld::List(list))
        }
        Value::Object(map) => {
            if map.len() == 1 {
                if let Some(inner) = map.get("/") {
                    match inner {
                        Value::String(text) => {
                            let cid = Cid::try_from(text.as_str())
                                .map_err(|e| anyhow!("invalid CID in DAG-JSON link: {e}"))?;
                            return Ok(Ipld::Link(cid));
                        }
                        Value::Object(bytes_map)
                            if bytes_map.len() == 1 && bytes_map.contains_key("bytes") =>
                        {
                            if let Some(Value::String(encoded)) = bytes_map.get("bytes") {
                                let bytes = STANDARD_NO_PAD.decode(encoded).map_err(|e| {
                                    anyhow!("invalid base64 in DAG-JSON bytes: {e}")
                                })?;
                                return Ok(Ipld::Bytes(bytes));
                            }
                        }
                        _ => {}
                    }
                }
            }
            let mut entries = BTreeMap::new();
            for (key, item) in map {
                entries.insert(key, json_to_ipld(item)?);
            }
            Ok(Ipld::Map(entries))
        }
    }
}

fn number_to_ipld(number: &serde_json::Number) -> Result<Ipld> {
    if let Some(value) = number.as_i64() {
        Ok(Ipld::Integer(value.into()))
    } else if let Some(value) = number.as_u64() {
        Ok(Ipld::Integer(value.into()))
    } else if let Some(value) = number.as_f64() {
        Ok(Ipld::Float(value))
    } else {
        bail!("unsupported JSON number in DAG-JSON input: {number}")
    }
}

/// Convert [`Ipld`] back to `serde_json::Value` using DAG-JSON conventions.
#[allow(clippy::option_if_let_else)]
pub fn ipld_to_json(ipld: &Ipld) -> Value {
    match ipld {
        Ipld::Null => Value::Null,
        Ipld::Bool(flag) => Value::Bool(*flag),
        Ipld::Integer(value) => {
            if let Ok(small) = i64::try_from(*value) {
                Value::Number(small.into())
            } else if let Ok(large) = u64::try_from(*value) {
                Value::Number(large.into())
            } else {
                Value::String(value.to_string())
            }
        }
        Ipld::Float(value) => {
            serde_json::Number::from_f64(*value).map_or(Value::Null, Value::Number)
        }
        Ipld::String(text) => Value::String(text.clone()),
        Ipld::Bytes(bytes) => {
            let mut inner = Map::new();
            inner.insert(
                "bytes".to_string(),
                Value::String(STANDARD_NO_PAD.encode(bytes)),
            );
            let mut outer = Map::new();
            outer.insert("/".to_string(), Value::Object(inner));
            Value::Object(outer)
        }
        Ipld::List(items) => Value::Array(items.iter().map(ipld_to_json).collect()),
        Ipld::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), ipld_to_json(item)))
                .collect(),
        ),
        Ipld::Link(cid) => {
            let mut outer = Map::new();
            outer.insert("/".to_string(), Value::String(cid.to_string()));
            Value::Object(outer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn link_maps_become_ipld_links() {
        // Not a valid CID: the link map must be rejected, not silently kept.
        assert!(json_to_ipld(json!({ "acl": { "/": "not-a-cid" } })).is_err());

        let valid = "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku";
        let json = json!({ "acl": { "/": valid } });
        let ipld = json_to_ipld(json.clone()).unwrap();
        let Ipld::Map(entries) = &ipld else {
            panic!("expected map");
        };
        assert!(matches!(entries.get("acl"), Some(Ipld::Link(_))));
        assert_eq!(ipld_to_json(&ipld), json);
    }

    #[test]
    fn bytes_round_trip() {
        let json = json!({ "blob": { "/": { "bytes": STANDARD_NO_PAD.encode(b"abc") } } });
        let ipld = json_to_ipld(json.clone()).unwrap();
        let Ipld::Map(entries) = &ipld else {
            panic!("expected map");
        };
        assert_eq!(entries.get("blob"), Some(&Ipld::Bytes(b"abc".to_vec())));
        assert_eq!(ipld_to_json(&ipld), json);
    }

    #[test]
    fn numbers_round_trip() {
        let json = json!({ "i": -5, "u": 5, "f": 1.5 });
        let ipld = json_to_ipld(json.clone()).unwrap();
        assert_eq!(ipld_to_json(&ipld), json);
    }

    #[test]
    fn maps_are_canonically_sorted_on_encode() {
        let json = json!({ "bb": 1, "a": 2, "b": 3 });
        let ipld = json_to_ipld(json).unwrap();
        let bytes = serde_ipld_dagcbor::to_vec(&ipld).unwrap();
        // DAG-CBOR sorts map keys length-first, then bytewise: "a", "b", "bb".
        let pos = |needle: &[u8]| {
            bytes
                .windows(needle.len())
                .position(|w| w == needle)
                .unwrap()
        };
        let a = pos(&[0x61, b'a']);
        let b = pos(&[0x61, b'b']);
        let bb = pos(&[0x62, b'b', b'b']);
        assert!(a < b && b < bb, "order was a={a} b={b} bb={bb}");
    }
}
