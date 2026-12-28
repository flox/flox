use std::cmp::Ordering;
use std::fmt::{self, Display, Formatter};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The coordinate of a catalog build,
/// `<src_rev_count>.<catalog_inputs_index>.<base_rev_count>`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(any(test, feature = "tests"), derive(proptest_derive::Arbitrary))]
pub struct BuildCoordinate {
    /// Revision count of the source the package was built from.
    src_rev_count: i64,
    /// Index of the catalog-inputs closure the package was built against:
    /// 0 for none, then 1 and up for each distinct closure.
    catalog_inputs_index: i64,
    /// Revision count of the base catalog the package was built against.
    base_rev_count: i64,
}

impl BuildCoordinate {
    pub fn new(src_rev_count: i64, catalog_inputs_index: i64, base_rev_count: i64) -> Self {
        Self {
            src_rev_count,
            catalog_inputs_index,
            base_rev_count,
        }
    }

    /// Canonical human readable label.
    /// The full coordinate for user contributed packages,
    /// abbreviated if part of a base catalog.
    /// If `source_is_base_catalog` is unknown or deliberately omitted,
    /// the full coordinate form is forced.
    pub fn label(&self, source_is_base_catalog: Option<bool>) -> BuildLabel<'_> {
        BuildLabel {
            coordinate: self,
            base_only: source_is_base_catalog == Some(true),
        }
    }
}

/// A newer build compares greater: coordinates are ordered by base revision,
/// then source revision, then catalog inputs index, each as a number.
impl Ord for BuildCoordinate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.base_rev_count
            .cmp(&other.base_rev_count)
            .then(self.src_rev_count.cmp(&other.src_rev_count))
            .then(self.catalog_inputs_index.cmp(&other.catalog_inputs_index))
    }
}

impl PartialOrd for BuildCoordinate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A [BuildCoordinate] as people read it, see [BuildCoordinate::label].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildLabel<'a> {
    coordinate: &'a BuildCoordinate,
    base_only: bool,
}

impl Display for BuildLabel<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.base_only {
            write!(f, "{}", self.coordinate.base_rev_count)
        } else {
            write!(
                f,
                "{}.{}.{}",
                self.coordinate.src_rev_count,
                self.coordinate.catalog_inputs_index,
                self.coordinate.base_rev_count
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn label_shortens_only_base_catalog_builds() {
        let coordinate = BuildCoordinate::new(1078696, 0, 1078696);
        assert_eq!(coordinate.label(Some(true)).to_string(), "1078696");
        assert_eq!(
            coordinate.label(Some(false)).to_string(),
            "1078696.0.1078696"
        );
        assert_eq!(
            coordinate.label(None).to_string(),
            "1078696.0.1078696",
            "source_is_base_catalog = None, forces full format"
        );
    }

    #[test]
    fn newer_builds_compare_greater() {
        let base = BuildCoordinate::new(42, 1, 1078696);
        // The base revision decides first, then the source, then the catalog inputs.
        assert!(BuildCoordinate::new(41, 0, 1078697) > base);
        assert!(BuildCoordinate::new(43, 0, 1078696) > base);
        assert!(BuildCoordinate::new(42, 2, 1078696) > base);
        // Parts compare as numbers, not as text.
        assert!(BuildCoordinate::new(10, 0, 1) > BuildCoordinate::new(9, 0, 1));
    }

    #[test]
    fn serializes_with_the_api_field_names() {
        let json = serde_json::to_value(BuildCoordinate::new(42, 2, 1078696)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "src_rev_count": 42,
                "catalog_inputs_index": 2,
                "base_rev_count": 1078696,
            })
        );
    }

    proptest! {
        #[test]
        fn round_trips_through_json(coordinate: BuildCoordinate) {
            let json = serde_json::to_string(&coordinate).unwrap();
            prop_assert_eq!(serde_json::from_str::<BuildCoordinate>(&json).unwrap(), coordinate);
        }
    }
}
