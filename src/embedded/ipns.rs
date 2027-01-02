//! IPNS record creation and verification.
//!
//! Implements the `IpnsEntry` protobuf and DAG-CBOR payload defined by the
//! IPNS Record and Protocol specification (`specs.ipfs.tech/ipns/ipns-record`):
//! Ed25519 signatures over `"ipns-signature:" || data`, a DAG-CBOR data map
//! (`Value`, `Validity`, `ValidityType`, `Sequence`, `TTL`) and the legacy V1
//! copies kept for backward compatibility with old consumers.

use std::collections::BTreeMap;
use std::str::FromStr;

use anyhow::{anyhow, bail, Context, Result};
use cid::multihash::Multihash;
use cid::Cid;
use ipld_core::ipld::Ipld;
use libp2p_identity::{PeerId, PublicKey};
use prost::Message;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

/// Record size limit from the spec: implementations must accept up to 10 KiB.
pub const MAX_IPNS_RECORD_SIZE: usize = 10 * 1024;

/// Suggested default TTL: five minutes in nanoseconds.
pub const DEFAULT_TTL_NS: u64 = 300_000_000_000;

const IPNS_SIGNATURE_PREFIX: &[u8] = b"ipns-signature:";

/// `IpnsEntry` protobuf, as specified by the IPNS Record specification.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct IpnsEntry {
    /// Legacy V1 copy of `data[Value]`.
    #[prost(bytes = "vec", optional, tag = "1")]
    pub value: Option<Vec<u8>>,
    /// Legacy V1 signature.
    #[prost(bytes = "vec", optional, tag = "2")]
    pub signature_v1: Option<Vec<u8>>,
    /// Legacy V1 copy of `data[ValidityType]`.
    #[prost(uint64, optional, tag = "3")]
    pub validity_type: Option<u64>,
    /// Legacy V1 copy of `data[Validity]`.
    #[prost(bytes = "vec", optional, tag = "4")]
    pub validity: Option<Vec<u8>>,
    /// Legacy V1 copy of `data[Sequence]`.
    #[prost(uint64, optional, tag = "5")]
    pub sequence: Option<u64>,
    /// Legacy V1 copy of `data[TTL]`.
    #[prost(uint64, optional, tag = "6")]
    pub ttl: Option<u64>,
    /// Public key, only needed when it cannot be inlined in the IPNS name.
    #[prost(bytes = "vec", optional, tag = "7")]
    pub pub_key: Option<Vec<u8>>,
    /// V2 signature over `"ipns-signature:" || data`.
    #[prost(bytes = "vec", optional, tag = "8")]
    pub signature_v2: Option<Vec<u8>>,
    /// V2 DAG-CBOR data map.
    #[prost(bytes = "vec", optional, tag = "9")]
    pub data: Option<Vec<u8>>,
}

/// The decoded, signature- and validity-checked contents of an IPNS record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedIpnsRecord {
    pub value: String,
    pub validity: String,
    pub validity_type: u64,
    pub sequence: u64,
    pub ttl: u64,
}

/// Parse an IPNS name (base36 `k51…`, base58 `12D3…`, or `/ipns/<name>`) into
/// the binary multihash form used for DHT keys (`/ipns/<BINARY_ID>`).
pub fn ipns_name_bytes(name: &str) -> Result<Vec<u8>> {
    let trimmed = name
        .strip_prefix("/ipns/")
        .unwrap_or(name)
        .trim_matches('/');
    if let Ok(peer_id) = PeerId::from_str(trimmed) {
        return Ok(peer_id.to_bytes());
    }
    let (_, bytes) =
        multibase::decode(trimmed).map_err(|e| anyhow!("invalid IPNS name {name:?}: {e}"))?;
    let cid = Cid::try_from(bytes.as_slice())
        .map_err(|e| anyhow!("invalid IPNS name CID {name:?}: {e}"))?;
    Ok(cid.hash().to_bytes())
}

/// The binary IPNS name for a 32-byte Ed25519 IPNS secret.
pub fn ipns_name_bytes_from_secret(secret: &[u8; 32]) -> Result<Vec<u8>> {
    let keypair = libp2p_identity::Keypair::ed25519_from_bytes(*secret)
        .map_err(|_| anyhow!("invalid IPNS Ed25519 secret"))?;
    let peer_id = PeerId::from_public_key(&keypair.public());
    Ok(peer_id.to_bytes())
}

fn format_validity(validity: OffsetDateTime) -> Result<String> {
    validity
        .format(&Rfc3339)
        .map_err(|e| anyhow!("failed to format IPNS validity: {e}"))
}

/// Build the DAG-CBOR data map for an IPNS record.
fn encode_record_data(
    value: &str,
    validity: &str,
    validity_type: u64,
    sequence: u64,
    ttl: u64,
) -> Result<Vec<u8>> {
    let mut map = BTreeMap::new();
    map.insert("Value".to_string(), Ipld::Bytes(value.as_bytes().to_vec()));
    map.insert(
        "Validity".to_string(),
        Ipld::Bytes(validity.as_bytes().to_vec()),
    );
    map.insert(
        "ValidityType".to_string(),
        Ipld::Integer(validity_type.into()),
    );
    map.insert("Sequence".to_string(), Ipld::Integer(sequence.into()));
    map.insert("TTL".to_string(), Ipld::Integer(ttl.into()));
    serde_ipld_dagcbor::to_vec(&Ipld::Map(map))
        .map_err(|e| anyhow!("failed to encode IPNS record data: {e}"))
}

fn decode_record_data(data: &[u8]) -> Result<VerifiedIpnsRecord> {
    let ipld = serde_ipld_dagcbor::from_slice::<Ipld>(data)
        .map_err(|e| anyhow!("failed to decode IPNS record data: {e}"))?;
    let Ipld::Map(map) = ipld else {
        bail!("IPNS record data is not a map");
    };
    let bytes_field = |key: &str| -> Result<Vec<u8>> {
        match map.get(key) {
            Some(Ipld::Bytes(value)) => Ok(value.clone()),
            _ => bail!("IPNS record data missing byte field {key}"),
        }
    };
    let int_field = |key: &str| -> Result<u64> {
        match map.get(key) {
            Some(Ipld::Integer(value)) => u64::try_from(*value)
                .map_err(|_| anyhow!("IPNS record data field {key} out of range")),
            _ => bail!("IPNS record data missing integer field {key}"),
        }
    };
    let value =
        String::from_utf8(bytes_field("Value")?).context("IPNS record Value is not valid UTF-8")?;
    let validity = String::from_utf8(bytes_field("Validity")?)
        .context("IPNS record Validity is not valid UTF-8")?;
    let validity_type = int_field("ValidityType")?;
    let sequence = int_field("Sequence")?;
    let ttl = int_field("TTL")?;
    Ok(VerifiedIpnsRecord {
        value,
        validity,
        validity_type,
        sequence,
        ttl,
    })
}

/// Create a signed, serialised `IpnsEntry` protobuf record.
///
/// `validity` is the RFC 3339 expiration timestamp, `sequence` the record
/// sequence number and `ttl` the cache hint in nanoseconds. The legacy V1
/// copies and signature are included so old consumers can still resolve the
/// name.
pub fn create_record(
    secret: &[u8; 32],
    value: &str,
    validity: OffsetDateTime,
    sequence: u64,
    ttl: u64,
) -> Result<Vec<u8>> {
    let keypair = libp2p_identity::Keypair::ed25519_from_bytes(*secret)
        .map_err(|_| anyhow!("invalid IPNS Ed25519 secret"))?;
    let validity = format_validity(validity)?;
    let data = encode_record_data(value, &validity, 0, sequence, ttl)?;

    let mut signed = IPNS_SIGNATURE_PREFIX.to_vec();
    signed.extend_from_slice(&data);
    let signature_v2 = keypair
        .sign(&signed)
        .map_err(|e| anyhow!("failed to sign IPNS record: {e}"))?;

    // Legacy V1 signature: value || validity || string(validityType).
    let mut v1_payload = value.as_bytes().to_vec();
    v1_payload.extend_from_slice(validity.as_bytes());
    v1_payload.extend_from_slice(b"0");
    let signature_v1 = keypair
        .sign(&v1_payload)
        .map_err(|e| anyhow!("failed to sign legacy IPNS record: {e}"))?;

    let entry = IpnsEntry {
        value: Some(value.as_bytes().to_vec()),
        signature_v1: Some(signature_v1),
        validity_type: Some(0),
        validity: Some(validity.as_bytes().to_vec()),
        sequence: Some(sequence),
        ttl: Some(ttl),
        pub_key: None,
        signature_v2: Some(signature_v2),
        data: Some(data),
    };
    let bytes = entry.encode_to_vec();
    if bytes.len() > MAX_IPNS_RECORD_SIZE {
        bail!(
            "IPNS record is {} bytes, above the {MAX_IPNS_RECORD_SIZE}-byte limit",
            bytes.len()
        );
    }
    Ok(bytes)
}

fn public_key_from_name(name_bytes: &[u8]) -> Result<PublicKey> {
    let peer_id =
        PeerId::from_bytes(name_bytes).map_err(|e| anyhow!("invalid IPNS name bytes: {e}"))?;
    let multihash: Multihash<64> = peer_id.into();
    if multihash.code() != 0x00 {
        bail!("public key is not inlined in IPNS name");
    }
    PublicKey::try_decode_protobuf(multihash.digest())
        .map_err(|e| anyhow!("failed to decode inlined public key: {e}"))
}

/// Verify a serialised `IpnsEntry` against its IPNS name.
///
/// Checks the size limit, the V2 signature, the legacy V1 field consistency,
/// the expiry and that the signing key matches the name. Fails on the first
/// error, as the spec requires.
pub fn verify_record(
    name_bytes: &[u8],
    record_bytes: &[u8],
    now: OffsetDateTime,
) -> Result<VerifiedIpnsRecord> {
    if record_bytes.len() > MAX_IPNS_RECORD_SIZE {
        bail!("IPNS record exceeds {MAX_IPNS_RECORD_SIZE} bytes");
    }
    let entry = IpnsEntry::decode(record_bytes)
        .map_err(|e| anyhow!("failed to decode IPNS IpnsEntry: {e}"))?;
    let data = entry
        .data
        .as_deref()
        .filter(|d| !d.is_empty())
        .ok_or_else(|| anyhow!("IPNS record has no data"))?;
    let signature_v2 = entry
        .signature_v2
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("IPNS record has no signatureV2"))?;

    let public_key = match entry.pub_key.as_deref().filter(|k| !k.is_empty()) {
        Some(pub_key) => PublicKey::try_decode_protobuf(pub_key)
            .map_err(|e| anyhow!("failed to decode IPNS pubKey: {e}"))?,
        None => public_key_from_name(name_bytes)?,
    };

    // The signing key must be the one the name is derived from.
    let derived_name = PeerId::from_public_key(&public_key).to_bytes();
    if derived_name != name_bytes {
        bail!("IPNS record signing key does not match the name");
    }

    let mut signed = IPNS_SIGNATURE_PREFIX.to_vec();
    signed.extend_from_slice(data);
    if !public_key.verify(&signed, signature_v2) {
        bail!("IPNS record signatureV2 verification failed");
    }

    let record = decode_record_data(data)?;

    // Legacy copies must agree with the signed data whenever present.
    if let Some(value) = &entry.value {
        if value != record.value.as_bytes() {
            bail!("IPNS record V1 value differs from V2 data");
        }
    }
    if let Some(validity) = &entry.validity {
        if validity != record.validity.as_bytes() {
            bail!("IPNS record V1 validity differs from V2 data");
        }
    }
    if let Some(validity_type) = entry.validity_type {
        if validity_type != record.validity_type {
            bail!("IPNS record V1 validityType differs from V2 data");
        }
    }
    if let Some(sequence) = entry.sequence {
        if sequence != record.sequence {
            bail!("IPNS record V1 sequence differs from V2 data");
        }
    }
    if let Some(ttl) = entry.ttl {
        if ttl != record.ttl {
            bail!("IPNS record V1 ttl differs from V2 data");
        }
    }

    if record.validity_type != 0 {
        bail!("unsupported IPNS validity type {}", record.validity_type);
    }
    let expiry = OffsetDateTime::parse(&record.validity, &Rfc3339)
        .map_err(|e| anyhow!("invalid IPNS validity timestamp {:?}: {e}", record.validity))?;
    if expiry <= now {
        bail!("IPNS record expired at {}", record.validity);
    }
    Ok(record)
}

/// The default validity window for a newly created record.
pub fn validity_after_now(lifetime_hours: u64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + Duration::hours(lifetime_hours.max(1).try_into().unwrap_or(1))
}

/// Whether `candidate` should replace `current` (both verified records).
#[allow(dead_code)] // used by the embedded network layer when merging DHT answers
pub fn is_newer(candidate: &VerifiedIpnsRecord, current: &VerifiedIpnsRecord) -> bool {
    candidate.sequence > current.sequence
        || (candidate.sequence == current.sequence && candidate.validity < current.validity)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> [u8; 32] {
        [0x42; 32]
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    #[test]
    fn name_bytes_round_trip_from_secret() {
        let name = ma_core::ipns_from_secret(secret()).unwrap();
        let from_name = ipns_name_bytes(&name).unwrap();
        let from_secret = ipns_name_bytes_from_secret(&secret()).unwrap();
        assert_eq!(from_name, from_secret);
    }

    #[test]
    fn created_record_verifies() {
        let name_bytes = ipns_name_bytes_from_secret(&secret()).unwrap();
        let bytes = create_record(
            &secret(),
            "/ipfs/bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
            now() + Duration::hours(24),
            7,
            DEFAULT_TTL_NS,
        )
        .unwrap();
        let record = verify_record(&name_bytes, &bytes, now()).unwrap();
        assert_eq!(record.sequence, 7);
        assert_eq!(record.ttl, DEFAULT_TTL_NS);
        assert!(record.value.starts_with("/ipfs/bafy"));
    }

    #[test]
    fn legacy_v1_fields_are_present_and_consistent() {
        let bytes = create_record(
            &secret(),
            "/ipfs/bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
            now() + Duration::hours(24),
            3,
            DEFAULT_TTL_NS,
        )
        .unwrap();
        let entry = IpnsEntry::decode(bytes.as_slice()).unwrap();
        assert_eq!(entry.sequence, Some(3));
        assert_eq!(entry.validity_type, Some(0));
        assert!(entry.signature_v1.is_some());
        assert!(entry.value.is_some());
    }

    #[test]
    fn tampered_data_is_rejected() {
        let name_bytes = ipns_name_bytes_from_secret(&secret()).unwrap();
        let bytes = create_record(
            &secret(),
            "/ipfs/bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
            now() + Duration::hours(24),
            1,
            DEFAULT_TTL_NS,
        )
        .unwrap();
        let entry = IpnsEntry::decode(bytes.as_slice()).unwrap();
        let mut data = entry.data.clone().unwrap();
        // Flip the last byte of the CBOR data map, keeping the V2 signature.
        *data.last_mut().unwrap() ^= 0x01;
        let forged = IpnsEntry {
            value: None,
            signature_v1: None,
            validity_type: None,
            validity: None,
            sequence: None,
            ttl: None,
            pub_key: None,
            signature_v2: entry.signature_v2,
            data: Some(data),
        };
        let err = verify_record(&name_bytes, &forged.encode_to_vec(), now()).unwrap_err();
        assert!(err.to_string().contains("signatureV2"), "{err}");
    }

    #[test]
    fn record_from_other_key_is_rejected() {
        let other_secret = [0x24; 32];
        let name_bytes = ipns_name_bytes_from_secret(&secret()).unwrap();
        let bytes = create_record(
            &other_secret,
            "/ipfs/bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
            now() + Duration::hours(24),
            1,
            DEFAULT_TTL_NS,
        )
        .unwrap();
        assert!(verify_record(&name_bytes, &bytes, now()).is_err());
    }

    #[test]
    fn expired_record_is_rejected() {
        let name_bytes = ipns_name_bytes_from_secret(&secret()).unwrap();
        let bytes = create_record(
            &secret(),
            "/ipfs/bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
            now() - Duration::hours(1),
            1,
            DEFAULT_TTL_NS,
        )
        .unwrap();
        assert!(verify_record(&name_bytes, &bytes, now()).is_err());
    }

    #[test]
    fn newer_record_wins() {
        let a = VerifiedIpnsRecord {
            value: "/ipfs/a".into(),
            validity: "2030-01-01T00:00:00Z".into(),
            validity_type: 0,
            sequence: 1,
            ttl: 0,
        };
        let b = VerifiedIpnsRecord {
            sequence: 2,
            ..a.clone()
        };
        assert!(is_newer(&b, &a));
        assert!(!is_newer(&a, &b));
    }
}
