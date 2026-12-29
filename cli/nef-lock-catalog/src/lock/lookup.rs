//! Batched lockless lookup engine.
//!
//! Turns a flat list of scanned catalog references into a single
//! `/build-inputs/lookup` request, then maps the response into a [BuildLock].
//!
//! The CLI only ever locks one logical set at a time — either a single NEF
//! package's references, or the union of the NEF dependencies of a manifest
//! build — so the public surface takes a plain list of references. The wire
//! protocol's per-group keying is an internal detail (one synthetic group).

use std::collections::{BTreeMap, BTreeSet};

use floxhub_client::{
    BuildInputsLookupRequest,
    BuildInputsLookupResponse,
    CatalogClientTrait,
    DEFAULT_STABILITY,
    FloxhubClientError,
    LookupGroup,
    ReferencesItem,
    UnresolvableEntry,
};
use tracing::{debug, instrument};

use crate::lock::build_lock::BuildLock;
use crate::lock::transform::build_lock_from_locked_inputs;
use crate::{CatalogRef, ProjectionError};

/// Synthetic key for the single wire group the CLI ever sends.
const LOOKUP_GROUP_KEY: &str = "default";

/// Failure modes of [lock_references].
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// The lookup reported unresolvable references. The lock fails as a whole
    /// and no partial lock is produced; each [UnresolvableEntry] carries its
    /// own `reference` and `chain`. Rendering is the caller's responsibility
    /// (ECO-94/A5).
    #[error("{} catalog reference(s) were unresolvable", .0.len())]
    Unresolvable(Vec<UnresolvableEntry>),

    /// Scanned non-base references without a direct root, with any advisory
    /// the server supplied for the same reference.
    #[error("The catalog lookup does not cover: {}.", render_uncovered(.missing))]
    UncoveredReferences {
        missing: BTreeMap<CatalogRef, Option<String>>,
    },

    /// A scanned catalog reference could not be encoded for the catalog lookup
    /// request (e.g. its wire key exceeds the 1024-character API limit).
    #[error("Catalog reference '{reference}' is invalid for lookup: {reason}.")]
    InvalidReference {
        reference: CatalogRef,
        reason: String,
    },

    /// The catalog lookup request itself failed.
    #[error(transparent)]
    Client(#[from] FloxhubClientError),

    /// Assembling the [BuildLock] from a successful response failed.
    #[error(transparent)]
    Transform(#[from] anyhow::Error),
}

fn render_uncovered(missing: &BTreeMap<CatalogRef, Option<String>>) -> String {
    missing
        .iter()
        .map(|(reference, kind)| match kind {
            Some(kind) => format!("{reference} (advisory: {kind})"),
            None => reference.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Lock a flat list of catalog references in a single request.
///
/// Builds the wire request internally (one synthetic group), performs one
/// `/build-inputs/lookup` call, and maps the response to a [BuildLock].
/// Returns [LockError::Unresolvable] if any reference is unresolvable.
/// References omitted from the resolved roots fail with
/// [LockError::UncoveredReferences], even if accompanied by an advisory.
#[instrument(skip(client, references), fields(references = references.len()))]
pub async fn lock_references(
    client: &impl CatalogClientTrait,
    references: BTreeSet<CatalogRef>,
) -> Result<BuildLock, LockError> {
    let request = build_request(&references)?;
    // The exact JSON POSTed to `/build-inputs/lookup`, for `--verbose`. Guarded
    // so the request is only serialized when the level is enabled.
    if tracing::enabled!(tracing::Level::DEBUG) {
        debug!(
            body = %serde_json::to_string(&request)
                .unwrap_or_else(|err| format!("<unserializable request: {err}>")),
            "catalog lookup request",
        );
    }

    let response = client.build_inputs_lookup(request).await?;
    lock_from_response(response, &references)
}

/// Convert the reference list into the generated wire request.
///
/// Wraps all references in a single [`floxhub_client::LookupGroup`].
/// `reference_point` is defaulted to `None` for now. The endpoint is
/// system-independent: the response carries source revs + DAG edges, which
/// carry no system, so the request has no system field.
fn build_request(references: &BTreeSet<CatalogRef>) -> Result<BuildInputsLookupRequest, LockError> {
    let group = LookupGroup {
        key: LOOKUP_GROUP_KEY.to_string(),
        references: references
            .iter()
            .map(wire_reference)
            .collect::<Result<Vec<_>, _>>()?,
    };

    Ok(BuildInputsLookupRequest {
        groups: vec![group],
        reference_point: None,
        // Catalog-input resolution is independent of the nixpkgs base-catalog
        // stability. The server accepts and ignores the field, and the spec
        // marks it deprecated, but older servers still read it, so send the
        // default stability until the field is dropped from the spec.
        stability: Some(DEFAULT_STABILITY.to_owned()),
    })
}

/// Render a scanned reference for the wire.
///
/// The scanner records references rooted at the NEF `catalogs` lambda parameter
/// (`catalogs.<catalog>.<package>`), but the catalog server's reference
/// namespace is catalog-relative (`<catalog>.<package>`). Drop the leading root
/// segment so the request matches what the server expects.
fn wire_reference(reference: &CatalogRef) -> Result<ReferencesItem, LockError> {
    // An attribute Nix would not read bare goes out quoted, which the dotted
    // wire format needs to stay unambiguous — it cannot express a name
    // containing a `.` any other way.
    //
    // ReferencesItem rejects wire keys exceeding the API's 1024-char limit.
    reference
        .wire_key()
        .parse()
        .map_err(
            |err: <ReferencesItem as std::str::FromStr>::Err| LockError::InvalidReference {
                reference: reference.clone(),
                reason: err.to_string(),
            },
        )
}

/// Map a lookup response into a [BuildLock], or fail with the unresolvable
/// references.
///
/// The CLI always sends exactly one group, keyed by [LOOKUP_GROUP_KEY], so
/// exactly one group in the response is ours. Extract that group rather than
/// merging across groups; locking multiple groups at once is not supported yet.
///
/// Boundary: if the group reports any unresolvable references, fail the whole
/// lock. `not_lockable` entries are advisories of any kind and never affect
/// completeness. Every scanned non-base reference must still select a root.
/// Dependency graphs are validated only when projecting a package for publish.
#[instrument(skip(response, references))]
fn lock_from_response(
    mut response: BuildInputsLookupResponse,
    references: &BTreeSet<CatalogRef>,
) -> Result<BuildLock, LockError> {
    let Some(group) = response.groups.remove(LOOKUP_GROUP_KEY) else {
        return Err(LockError::Transform(anyhow::anyhow!(
            "The server returned no group for our request; nothing to lock."
        )));
    };

    // Any unresolvable references fail the whole lock with no partial output.
    if !group.unresolvable.is_empty() {
        debug!(
            unresolvable = group.unresolvable.len(),
            "lookup reported unresolvable references"
        );
        return Err(LockError::Unresolvable(group.unresolvable));
    }

    let direct = group.matched.keys();

    debug!(resolved = group.lock.len(), "all references resolved");

    let lock = build_lock_from_locked_inputs(group.lock, direct)?;
    match lock.select_roots(references) {
        Ok(_) => Ok(lock),
        Err(ProjectionError::Stale(error)) => Err(LockError::UncoveredReferences {
            missing: error
                .missing
                .into_iter()
                .map(|reference| {
                    let kind = group
                        .not_lockable
                        .get(&reference.wire_key())
                        .map(|advisory| advisory.kind.clone());
                    (reference, kind)
                })
                .collect(),
        }),
        Err(error) => Err(LockError::Transform(error.into())),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn build_request_maps_references() {
        let references = BTreeSet::from([
            CatalogRef::new_unchecked("catalogs.myorg.hello"),
            CatalogRef::new_unchecked("catalogs.myorg.world"),
        ]);

        let wire = build_request(&references).unwrap();

        // All references collapse into a single wire group, and the leading
        // `catalogs` root segment is dropped — the server's reference namespace
        // is catalog-relative (`<catalog>.<package>`).
        assert_eq!(wire.groups.len(), 1);
        assert_eq!(
            serde_json::to_value(&wire.groups[0].references).unwrap(),
            json!(["myorg.hello", "myorg.world"])
        );
        assert_eq!(
            serde_json::to_value(&wire.stability).unwrap(),
            json!(DEFAULT_STABILITY)
        );
        assert!(wire.reference_point.is_none());
        assert!(
            serde_json::to_value(&wire)
                .unwrap()
                .get("response_version")
                .is_none()
        );
    }

    #[test]
    fn r11_success_fixture_locks() {
        let response: BuildInputsLookupResponse = serde_json::from_str(include_str!(
            "../../test_data/build_inputs_lookup/success.json"
        ))
        .expect("success fixture deserializes");

        let lock = lock_from_response(response, &BTreeSet::new()).expect("success fixture locks");
        let value: serde_json::Value =
            serde_json::from_str(&crate::lock::transform::render_builder_lock(&lock).unwrap())
                .unwrap();

        assert_eq!(value["version"], json!(2));
        assert_eq!(
            value["catalogs"]["myorg"]["packages"]["entries"]["hello"]["build_type"],
            json!("nef")
        );
        assert_eq!(
            value["catalogs"]["myorg"]["packages"]["entries"]["hello"]["source"],
            json!({
                "type": "git",
                "url": "https://example.com/repo",
                "rev": "abc123",
                "ref": "refs/heads/main",
                "dir": "."
            })
        );
    }

    /// The server's canonical keys and dotted reference names must not be conflated.
    #[test]
    fn success_fixture_projects_by_its_own_reference() {
        let response: BuildInputsLookupResponse = serde_json::from_str(include_str!(
            "../../test_data/build_inputs_lookup/success.json"
        ))
        .expect("success fixture deserializes");
        let lock = lock_from_response(response, &BTreeSet::new()).expect("success fixture locks");

        let references = BTreeSet::from([CatalogRef::new_unchecked("catalogs.myorg.hello")]);
        let closure = lock
            .project_package(&references)
            .expect("the lock's own reference is covered");

        assert_eq!(closure.direct_inputs, vec!["myorg/hello".to_string()]);
        assert_eq!(
            closure.locked_inputs["myorg/hello"],
            floxhub_client::LockedInputEntry::try_from(&lock.locked_inputs["myorg/hello"]).unwrap()
        );
    }

    #[test]
    fn wire_nar_hash_survives_write_and_read() {
        let mut wire: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/build_inputs_lookup/success.json"
        ))
        .unwrap();
        wire["version"] = json!(1);
        wire["groups"][LOOKUP_GROUP_KEY]["lock"]["myorg/hello"]["source"]["narHash"] =
            json!("sha256-wire-extra");
        let response: BuildInputsLookupResponse = serde_json::from_value(wire).unwrap();
        let lock = lock_from_response(response, &BTreeSet::new()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.lock");
        crate::write_lock(&lock, &path).unwrap();
        let read = crate::read_lock(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&read.locked_inputs["myorg/hello"].source).unwrap()["narHash"],
            json!("sha256-wire-extra")
        );
        let closure = read
            .project_package(&BTreeSet::from([CatalogRef::new_unchecked(
                "catalogs.myorg.hello",
            )]))
            .unwrap();
        assert_eq!(
            closure.locked_inputs["myorg/hello"].source.extra["narHash"],
            json!("sha256-wire-extra")
        );
    }

    #[test]
    fn r11_partial_fixture_is_unresolvable() {
        let response: BuildInputsLookupResponse = serde_json::from_str(include_str!(
            "../../test_data/build_inputs_lookup/partial.json"
        ))
        .expect("partial fixture deserializes");

        let err = lock_from_response(response, &BTreeSet::new())
            .expect_err("partial fixture fails the lock");

        match err {
            LockError::Unresolvable(entries) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].reference, "myorg.missing-dep");
                assert_eq!(entries[0].chain, vec![
                    "myorg.hello".to_string(),
                    "myorg.missing-dep".to_string(),
                ]);
            },
            other => panic!("expected LockError::Unresolvable, got {other:?}"),
        }
    }

    #[test]
    fn base_only_wire_locks_without_a_root() {
        let response: BuildInputsLookupResponse = serde_json::from_value(json!({
            "version": 1,
            "groups": {"default": {
                "lock": {}, "matched": {}, "unresolvable": [],
                "not_lockable": {"nixpkgs.python3Packages.*": {"kind": "base_catalog"}}
            }}
        }))
        .expect("shared model parses the wire response");
        assert_eq!(response.version, 1);
        assert_eq!(
            response.groups[LOOKUP_GROUP_KEY].not_lockable["nixpkgs.python3Packages.*"].kind,
            "base_catalog"
        );

        let lock =
            lock_from_response(response, &BTreeSet::new()).expect("base-only group is usable");
        assert!(lock.direct_inputs.is_empty());
        assert!(lock.locked_inputs.is_empty());
        assert_eq!(
            crate::lock::transform::build_catalog_trees(&lock).unwrap(),
            json!({})
        );
    }

    #[test]
    fn mixed_group_keeps_only_lockable_roots() {
        let mut response: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/build_inputs_lookup/success.json"
        ))
        .unwrap();
        response["version"] = json!(1);
        response["groups"][LOOKUP_GROUP_KEY]["not_lockable"] =
            json!({"nixpkgs.hello": {"kind": "base_catalog"}});
        let response: BuildInputsLookupResponse = serde_json::from_value(response).unwrap();

        let lock = lock_from_response(response, &BTreeSet::new()).expect("mixed group is usable");
        assert_eq!(
            lock.direct_inputs,
            BTreeSet::from(["myorg/hello".to_string()])
        );
        assert_eq!(lock.locked_inputs.len(), 1);
        let value: serde_json::Value =
            serde_json::from_str(&crate::lock::transform::render_builder_lock(&lock).unwrap())
                .unwrap();
        assert!(value["catalogs"].get("nixpkgs").is_none());
    }

    /// An advisory the CLI does not recognize, on an otherwise complete
    /// response, leaves the lock exactly as it would be without it.
    #[test]
    fn unfamiliar_advisory_on_a_complete_response_leaves_the_lock_unchanged() {
        let success: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/build_inputs_lookup/success.json"
        ))
        .unwrap();
        let render = |response: serde_json::Value| {
            let lock =
                lock_from_response(serde_json::from_value(response).unwrap(), &BTreeSet::new())
                    .expect("response locks");
            crate::lock::transform::render_builder_lock(&lock).unwrap()
        };
        let expected = render(success.clone());

        let mut with_advisory = success;
        with_advisory["groups"][LOOKUP_GROUP_KEY]["not_lockable"] =
            json!({"other.hello": {"kind": "future_kind"}});

        assert_eq!(render(with_advisory), expected);
    }

    /// Nonempty `unresolvable` marks an incomplete group whatever advisories
    /// accompany it.
    #[test]
    fn unresolvable_still_fails_with_any_advisory() {
        for advisory in [
            json!({"nixpkgs.hello": {"kind": "base_catalog"}}),
            json!({"other.hello": {"kind": "future_kind"}}),
        ] {
            let mut response: serde_json::Value = serde_json::from_str(include_str!(
                "../../test_data/build_inputs_lookup/partial.json"
            ))
            .unwrap();
            response["version"] = json!(1);
            response["groups"][LOOKUP_GROUP_KEY]["not_lockable"] = advisory.clone();
            let response: BuildInputsLookupResponse = serde_json::from_value(response).unwrap();
            assert!(
                matches!(
                    lock_from_response(response, &BTreeSet::new()),
                    Err(LockError::Unresolvable(entries)) if entries.len() == 1
                ),
                "advisory {advisory}"
            );
        }
    }

    #[test]
    fn wire_reference_accepts_1024_chars_and_rejects_1025_chars() {
        let prefix = "myorg.";
        let max_pkg = "a".repeat(1024 - prefix.len());
        let at_limit = CatalogRef::new_unchecked(&format!("catalogs.{prefix}{max_pkg}"));
        assert_eq!(at_limit.wire_key().len(), 1024);
        let item = wire_reference(&at_limit).expect("1024-char wire key should succeed");
        assert_eq!(item.as_str(), at_limit.wire_key());

        let over_limit = CatalogRef::new_unchecked(&format!("catalogs.{prefix}{max_pkg}b"));
        assert_eq!(over_limit.wire_key().len(), 1025);
        let err = build_request(&BTreeSet::from([at_limit, over_limit.clone()]))
            .expect_err("1025-char wire key should fail cleanly");
        assert!(
            matches!(
                err,
                LockError::InvalidReference { ref reference, ref reason }
                    if reference == &over_limit && reason.contains("1024")
            ),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn lock_references_rejects_overlong_reference_without_network() {
        let over_limit = CatalogRef::new_unchecked(&format!("catalogs.myorg.{}", "a".repeat(1020)));
        assert!(over_limit.wire_key().len() > 1024);

        let client = floxhub_client::client::test_helpers::new_noop();
        let err = lock_references(&client, BTreeSet::from([over_limit.clone()]))
            .await
            .expect_err("overlong reference should fail before calling catalog");
        assert!(
            matches!(
                err,
                LockError::InvalidReference { ref reference, .. } if reference == &over_limit
            ),
            "unexpected error: {err:?}"
        );
    }
}
