use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::RwLock;

pub use ma_core::{
    normalize_principal, AclMap, CapabilityEntry, CAP_CRUD, CAP_IDENTITY_PUBLISH, CAP_IPFS,
    GROUP_PREFIX, LOCAL_ENTITY_WILDCARD,
};

/// In-memory cache of named ACLs.
///
/// Key convention: `"acls.<name>"` → named ACL `AclMap`.
pub type AclCache = Arc<RwLock<HashMap<String, AclMap>>>;

/// Create a new empty [`AclCache`].
pub fn new_acl_cache() -> AclCache {
    Arc::new(RwLock::new(HashMap::new()))
}

/// In-memory cache of named ACL groups — flat DID-member lists.
///
/// Backs the `+<name>` group-principal syntax in any [`AclMap`]: `+gurus`
/// resolves by looking up `"gurus"` here. Populated from the manifest's
/// `grp` map (CRUD-addressed as `/grp/<name>`), including the special
/// `"owners"` entry (same storage as any other group, just protected
/// against deletion — see `crud/grp.rs`).
pub type GroupCache = Arc<RwLock<HashMap<String, Vec<String>>>>;

/// Create a new empty [`GroupCache`].
pub fn new_group_cache() -> GroupCache {
    Arc::new(RwLock::new(HashMap::new()))
}

/// Return `true` if `caller` is in the in-memory owners list.
///
/// Owners always pass transport and CRUD gates unconditionally — call this
/// before [`check_full`] to guarantee they can never be locked out.
pub fn is_owner(owners: &[String], caller: &str) -> bool {
    let normalized = normalize_principal(caller);
    owners.iter().any(|o| normalize_principal(o) == normalized)
}

/// Fetch an ACL document by CID from IPFS and deserialise it as [`AclMap`].
///
/// The document is validated as well as decoded: a malformed principal key can
/// never match a caller, so accepting it would turn an authoring mistake into
/// a silent deny.
pub async fn load_acl_from_cid(kubo_rpc_url: &str, cid: &str) -> Result<AclMap> {
    let acl = crate::content::dag_get::<AclMap>(kubo_rpc_url, cid)
        .await
        .with_context(|| format!("fetching ACL document {cid}"))?;
    ma_core::validate_acl_map(&acl).with_context(|| format!("validating ACL document {cid}"))?;
    Ok(acl)
}

/// Normalise a caller DID for ACL evaluation.
///
/// `did:ma:<our_did>#<fragment>` becomes `#<fragment>`, a bare
/// `did:ma:<our_did>` becomes `#`, and every other identity is passed through
/// unchanged ([`normalize_principal`] still strips fragments from foreign
/// DID-URLs). See `core/ma-acl-v1.md` §4 — every ACL gate MUST normalise the
/// caller the same way.
#[must_use]
pub fn normalise_caller(from: &str, our_did: &str) -> String {
    if from == our_did {
        return LOCAL_ENTITY_WILDCARD.to_string();
    }
    from.strip_prefix(our_did)
        .and_then(|rest| rest.strip_prefix('#'))
        .map_or_else(|| from.to_string(), |fragment| format!("#{fragment}"))
}

/// Shared, mutable root transport-gate ACL.
///
/// An empty map means deny-all — nothing is allowed until a manifest or
/// owner explicitly sets an ACL.
pub type SharedAcl = Arc<RwLock<AclMap>>;

/// Create a new [`SharedAcl`] from an initial [`AclMap`].
pub fn new_shared_acl(map: AclMap) -> SharedAcl {
    Arc::new(RwLock::new(map))
}

/// Uniform async ACL check with group expansion.
///
/// Implements the mandatory evaluation order of `core/ma-acl-v1.md` §7:
///
/// 1. Direct principal entry (terminal — allow or deny).
/// 2. Local-actor principal `"#"` for local callers (terminal).
/// 3. Global wildcard `"*"` (terminal).
/// 4. Group principals: deny groups first (a group that cannot be resolved
///    denies), then allow groups (a group that cannot be resolved contributes
///    no members).
/// 5. Default deny.
///
/// `caps` uses OR semantics — the caller only needs to satisfy one. `caller`
/// MUST be normalised first with [`normalise_caller`]; this function only
/// strips fragments from foreign DID-URLs via `normalize_principal`.
///
/// Use `|_| async { Ok(vec![]) }` as `resolve_group` when group resolution
/// is not available (e.g. at the transport gate before the manifest loads).
pub async fn check_full<F, Fut>(
    acl: &AclMap,
    caller: &str,
    caps: &[&str],
    resolve_group: F,
) -> Result<()>
where
    F: Fn(&str) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<String>>>,
{
    let normalized = normalize_principal(caller);

    // Steps 1-3 — direct principal, local-actor ("#") and global wildcard
    // ("*") entries. The first entry that matches the caller decides, whether
    // it allows or denies; a match never falls through to group principals.
    let mut matched = false;

    if let Some(entry) = acl.get(normalized) {
        matched = true;
        if entry_allows(entry, caps) {
            return Ok(());
        }
    }
    if !matched && normalized.starts_with('#') {
        if let Some(entry) = acl.get(LOCAL_ENTITY_WILDCARD) {
            matched = true;
            if entry_allows(entry, caps) {
                return Ok(());
            }
        }
    }
    if !matched {
        if let Some(entry) = acl.get("*") {
            matched = true;
            if entry_allows(entry, caps) {
                return Ok(());
            }
        }
    }
    if matched {
        return Err(anyhow::anyhow!(
            "access denied for {caller}: none of {caps:?} permitted"
        ));
    }

    // Step 4 — group principals (async). Deny groups are checked first and
    // fail closed: a deny group that cannot be resolved denies.
    for (key, entry) in acl {
        if !key.starts_with(GROUP_PREFIX) || !matches!(entry, CapabilityEntry::Deny) {
            continue;
        }
        let members = resolve_group(key)
            .await
            .with_context(|| format!("resolving deny group {key} for {caller}"))?;
        if members.iter().any(|m| normalize_principal(m) == normalized) {
            return Err(anyhow::anyhow!("access denied for {caller} (group {key})"));
        }
    }
    // Allow groups: a group that cannot be resolved contributes no members.
    for (key, entry) in acl {
        if !key.starts_with(GROUP_PREFIX) {
            continue;
        }
        let CapabilityEntry::Allow(cap_set) = entry else {
            continue;
        };
        let Ok(members) = resolve_group(key).await else {
            continue;
        };
        if members.iter().any(|m| normalize_principal(m) == normalized)
            && caps
                .iter()
                .any(|c| cap_set.contains(*c) || cap_set.contains("*"))
        {
            return Ok(());
        }
    }

    Err(anyhow::anyhow!(
        "access denied for {caller}: none of {caps:?} permitted"
    ))
}

/// Return `true` when `entry` grants at least one of `caps`.
fn entry_allows(entry: &CapabilityEntry, caps: &[&str]) -> bool {
    match entry {
        CapabilityEntry::Deny => false,
        CapabilityEntry::Allow(cap_set) => caps
            .iter()
            .any(|c| cap_set.contains(*c) || cap_set.contains("*")),
    }
}

#[cfg(test)]
mod tests {
    use ma_core::{check_cap, AclMap, CapabilityEntry, CAP_INBOX, CAP_IPFS};

    fn allow(caps: &[&str]) -> CapabilityEntry {
        CapabilityEntry::from_caps(caps.iter().copied())
    }

    fn m(entries: &[(&str, CapabilityEntry)]) -> AclMap {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn wildcard_inbox_allows_inbox() {
        let acl = m(&[("*", allow(&["inbox"]))]);
        assert!(check_cap(&acl, "did:ma:alice", CAP_INBOX).is_ok());
    }

    #[test]
    fn wildcard_inbox_denies_ipfs() {
        let acl = m(&[("*", allow(&["inbox"]))]);
        assert!(check_cap(&acl, "did:ma:alice", CAP_IPFS).is_err());
    }

    #[test]
    fn explicit_deny_wins_over_wildcard_allow() {
        let acl = m(&[
            ("*", allow(&["inbox", "ipfs"])),
            ("did:ma:bandit", CapabilityEntry::Deny),
        ]);
        assert!(check_cap(&acl, "did:ma:bandit", CAP_INBOX).is_err());
    }

    #[test]
    fn exact_match_restricts_below_wildcard() {
        let acl = m(&[
            ("*", allow(&["inbox", "ipfs"])),
            ("did:ma:bob", allow(&["inbox"])),
        ]);
        assert!(check_cap(&acl, "did:ma:bob", CAP_INBOX).is_ok());
        assert!(check_cap(&acl, "did:ma:bob", CAP_IPFS).is_err());
    }

    #[test]
    fn did_url_caller_is_normalized() {
        let acl = m(&[("did:ma:alice", allow(&["inbox", "ipfs"]))]);
        assert!(check_cap(&acl, "did:ma:alice#sign", CAP_INBOX).is_ok());
    }

    #[test]
    fn default_deny_when_no_matching_entries() {
        assert!(check_cap(&AclMap::new(), "did:ma:alice", CAP_INBOX).is_err());
    }

    #[tokio::test]
    async fn check_full_or_semantics() {
        // Caller has "write"; asking for ["read", "write"] — first matching cap wins.
        use super::check_full;
        let acl = m(&[("did:ma:alice", allow(&["write"]))]);
        let result = check_full(&acl, "did:ma:alice", &["read", "write"], |_| async {
            Ok(vec![])
        })
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn check_full_direct_deny_beats_group_allow() {
        // Alice is directly denied AND a member of an allow group — direct deny wins.
        use super::check_full;
        let acl = m(&[
            ("did:ma:alice", CapabilityEntry::Deny),
            ("+carlotta.friends", allow(&["fortune"])),
        ]);
        let result = check_full(&acl, "did:ma:alice", &["fortune"], |g| {
            let g = g.to_string();
            async move {
                if g == "+carlotta.friends" {
                    Ok(vec!["did:ma:alice".to_string()])
                } else {
                    Ok(vec![])
                }
            }
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_groups_accumulate_caps() {
        // Alice is in two groups with different caps; she should have both.
        use super::check_full;
        let acl = m(&[
            ("+project.readers", allow(&["read"])),
            ("+project.writers", allow(&["write"])),
        ]);
        let resolve = |_g: &str| async move { Ok(vec!["did:ma:alice".to_string()]) };
        // Check read via readers group.
        let r1 = check_full(&acl, "did:ma:alice", &["read"], resolve).await;
        assert!(r1.is_ok());
        // Check write via writers group.
        let r2 = check_full(&acl, "did:ma:alice", &["write"], resolve).await;
        assert!(r2.is_ok());
        // Bob is not in any group.
        let r3 = check_full(&acl, "did:ma:bob", &["read"], |_| async { Ok(vec![]) }).await;
        assert!(r3.is_err());
    }

    #[tokio::test]
    async fn check_full_group_name_is_an_opaque_key() {
        // A dotted name is a single flat key looked up verbatim; it selects no
        // hierarchy (core/ma-acl-v1.md §3).
        use super::check_full;
        let acl = m(&[("+alice.project4.admins", allow(&["admin"]))]);
        let result = check_full(&acl, "did:ma:alice", &["admin"], |g| {
            let g = g.to_string();
            async move {
                if g == "+alice.project4.admins" {
                    Ok(vec!["did:ma:alice".to_string()])
                } else {
                    Ok(vec![])
                }
            }
        })
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn check_full_allow_via_allow_entry() {
        use super::check_full;
        let acl = m(&[("did:ma:alice", allow(&["read"]))]);
        let result = check_full(&acl, "did:ma:alice", &["read"], |_| async { Ok(vec![]) }).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn check_full_deny_wins_over_wildcard_allow() {
        use super::check_full;
        let acl = m(&[
            ("*", allow(&["inbox", "ipfs"])),
            ("did:ma:bandit", CapabilityEntry::Deny),
        ]);
        let result = check_full(&acl, "did:ma:bandit", &["inbox"], |_| async { Ok(vec![]) }).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_group_allow() {
        use super::check_full;
        let acl = m(&[("+carlotta.friends", allow(&["fortune"]))]);
        let result = check_full(&acl, "did:ma:alice", &["fortune"], |g| {
            let g = g.to_string();
            async move {
                if g == "+carlotta.friends" {
                    Ok(vec!["did:ma:alice".to_string()])
                } else {
                    Ok(vec![])
                }
            }
        })
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn check_full_group_deny() {
        use super::check_full;
        let acl = m(&[("+alice.enemies", CapabilityEntry::Deny)]);
        let result = check_full(&acl, "did:ma:alice", &["fortune"], |g| {
            let g = g.to_string();
            async move {
                if g == "+alice.enemies" {
                    Ok(vec!["did:ma:alice".to_string()])
                } else {
                    Ok(vec![])
                }
            }
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_group_deny_wins_over_group_allow() {
        use super::check_full;
        let acl = m(&[
            ("+alice.enemies", CapabilityEntry::Deny),
            ("+alice.friends", allow(&["fortune"])),
        ]);
        // alice is in both groups — deny wins.
        let result = check_full(&acl, "did:ma:alice", &["fortune"], |g| {
            let _g = g.to_string();
            async move { Ok(vec!["did:ma:alice".to_string()]) }
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_group_non_member_denied() {
        use super::check_full;
        let acl = m(&[("+carlotta.friends", allow(&["fortune"]))]);
        let result = check_full(&acl, "did:ma:stranger", &["fortune"], |_| async {
            Ok(vec![])
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_local_actor_principal_allow_and_deny() {
        use super::check_full;
        let acl = m(&[("#", allow(&["inbox"]))]);
        assert!(
            check_full(&acl, "#root", &["inbox"], |_| async { Ok(vec![]) })
                .await
                .is_ok()
        );
        assert!(
            check_full(&acl, "did:ma:remote", &["inbox"], |_| async { Ok(vec![]) })
                .await
                .is_err()
        );

        let deny_local = m(&[("#", CapabilityEntry::Deny)]);
        assert!(
            check_full(&deny_local, "#root", &["inbox"], |_| async { Ok(vec![]) })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn check_full_local_actor_deny_is_terminal() {
        // A "#"/explicit entry that matched terminates evaluation even when a
        // group would allow the caller (core/ma-acl-v1.md §7 step 2).
        use super::check_full;
        let acl = m(&[
            ("#", CapabilityEntry::Deny),
            ("+friends", allow(&["fortune"])),
        ]);
        let result = check_full(&acl, "#root", &["fortune"], |_| async {
            Ok(vec!["#root".to_string()])
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_direct_entry_without_cap_does_not_fall_through() {
        // Alice has a direct entry that does not grant "fortune"; the allow
        // group MUST NOT rescue her (core/ma-acl-v1.md §7 step 1 and rule 2).
        use super::check_full;
        let acl = m(&[
            ("did:ma:alice", allow(&["inbox"])),
            ("+friends", allow(&["fortune"])),
        ]);
        let result = check_full(&acl, "did:ma:alice", &["fortune"], |_| async {
            Ok(vec!["did:ma:alice".to_string()])
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_unresolvable_deny_group_denies() {
        // A deny group whose member list cannot be fetched denies (fail closed),
        // even though another group would allow the caller.
        use super::check_full;
        let acl = m(&[
            ("+banned", CapabilityEntry::Deny),
            ("+friends", allow(&["fortune"])),
        ]);
        let result = check_full(&acl, "did:ma:alice", &["fortune"], |key| {
            let key = key.to_string();
            async move {
                if key == "+banned" {
                    Err(anyhow::anyhow!("group cid unreachable"))
                } else {
                    Ok(vec!["did:ma:alice".to_string()])
                }
            }
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_full_unresolvable_allow_group_contributes_nothing() {
        use super::check_full;
        let acl = m(&[("+friends", allow(&["fortune"]))]);
        let result = check_full(&acl, "did:ma:alice", &["fortune"], |_| async {
            Err(anyhow::anyhow!("group cid unreachable"))
        })
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn normalise_caller_maps_local_identities_to_hash_principals() {
        use super::normalise_caller;
        let our_did = "did:ma:ours";
        assert_eq!(normalise_caller("did:ma:ours#root", our_did), "#root");
        assert_eq!(normalise_caller("did:ma:ours", our_did), "#");
        assert_eq!(
            normalise_caller("did:ma:remote#agent", our_did),
            "did:ma:remote#agent"
        );
        assert_eq!(normalise_caller("#root", our_did), "#root");
    }
}
