use std::collections::BTreeMap;

use super::{LockedPackageCatalog, LockedPackageFlake};

/// A trait for listing the outputs of packages.
///
/// This helps paper over the fact that outputs are stored
/// in different ways for different locked package types.
///
/// This is implemented as a trait rather than a method on [`LockedPackage`]
/// because we don't list outputs for [`LockedPackageStorePath`].
pub trait PackageOutputs {
    fn outputs(&self) -> BTreeMap<String, String>;
    fn outputs_to_install(&self) -> Option<Vec<String>>;
    /// Returns the list of all outputs for the package.
    fn all_outputs(&self) -> Vec<String> {
        self.outputs().keys().cloned().collect::<Vec<_>>()
    }
    /// Returns the sorted, deduplicated list of outputs to install.
    fn deduped_outputs_to_install(&self) -> Option<Vec<String>> {
        self.outputs_to_install().map(|mut output_list| {
            output_list.sort();
            output_list.dedup();
            output_list
        })
    }
    /// Returns `true` if `outputs_to_install` exists and matches the
    /// full list of outputs.
    fn outputs_match_outputs_to_install(&self) -> Option<bool> {
        self.deduped_outputs_to_install().map(|outputs_to_install| {
            let mut sorted_all_outputs = self.all_outputs();
            sorted_all_outputs.sort();
            sorted_all_outputs.dedup();
            outputs_to_install == sorted_all_outputs
        })
    }
}

impl PackageOutputs for LockedPackageCatalog {
    fn outputs(&self) -> BTreeMap<String, String> {
        self.outputs.clone()
    }

    fn outputs_to_install(&self) -> Option<Vec<String>> {
        self.outputs_to_install.clone()
    }
}

impl PackageOutputs for LockedPackageFlake {
    fn outputs(&self) -> BTreeMap<String, String> {
        self.locked_installable.outputs.clone()
    }

    fn outputs_to_install(&self) -> Option<Vec<String>> {
        self.locked_installable.outputs_to_install.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockOutputs {
        outputs: BTreeMap<String, String>,
        outputs_to_install: Option<Vec<String>>,
    }

    impl PackageOutputs for MockOutputs {
        fn outputs(&self) -> BTreeMap<String, String> {
            self.outputs.clone()
        }

        fn outputs_to_install(&self) -> Option<Vec<String>> {
            self.outputs_to_install.clone()
        }
    }

    #[test]
    fn deduped_outputs_to_install_sorts_and_dedups_non_consecutive_duplicates() {
        let dupes = MockOutputs {
            outputs: BTreeMap::new(),
            outputs_to_install: Some(vec![
                "out".to_string(),
                "bin".to_string(),
                "out".to_string(),
            ]),
        };
        assert_eq!(
            dupes.deduped_outputs_to_install(),
            Some(vec!["bin".to_string(), "out".to_string()])
        );

        let unspecified = MockOutputs {
            outputs: BTreeMap::new(),
            outputs_to_install: None,
        };
        assert_eq!(unspecified.deduped_outputs_to_install(), None);
    }

    #[test]
    fn outputs_match_outputs_to_install_dedups_non_consecutive_duplicates() {
        let outputs = BTreeMap::from([
            ("out".to_string(), "/nix/store/out".to_string()),
            ("bin".to_string(), "/nix/store/bin".to_string()),
        ]);

        let matching = MockOutputs {
            outputs: outputs.clone(),
            outputs_to_install: Some(vec![
                "bin".to_string(),
                "out".to_string(),
                "bin".to_string(),
            ]),
        };
        assert_eq!(matching.outputs_match_outputs_to_install(), Some(true));

        let partial = MockOutputs {
            outputs: outputs.clone(),
            outputs_to_install: Some(vec!["out".to_string()]),
        };
        assert_eq!(partial.outputs_match_outputs_to_install(), Some(false));

        let unspecified = MockOutputs {
            outputs,
            outputs_to_install: None,
        };
        assert_eq!(unspecified.outputs_match_outputs_to_install(), None);
    }
}
