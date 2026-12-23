//! How the CLI names a build and links to it on FloxHub.

use std::fmt::{Display, Formatter};

use anyhow::Result;
use flox_core::data::BuildCoordinate;
use itertools::Itertools;
use url::Url;

/// One line of the `Builds:` block: a build and the systems it was built for.
#[derive(Debug)]
pub struct CoordinateLine {
    pub coordinate: BuildCoordinate,
    pub source_is_base_catalog: bool,
    pub systems: Vec<String>,
}

/// Renders `<coordinate>\t<systems>`, used with [table_writer](crate::utils::table::table_writer) to align the cells.
impl Display for CoordinateLine {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let label = self.coordinate.label(Some(self.source_is_base_catalog));
        let systems = self.systems.iter().sorted().join(", ");
        write!(f, "{label}\t{systems}")
    }
}

/// The package's page on FloxHub, which lists the base catalog as `base`.
///
/// `attr_path` is `/`-separated; a package without a catalog is a base
/// catalog package.
pub fn package_page_url(
    floxhub_base_url: &Url,
    catalog: Option<&str>,
    attr_path: &str,
) -> Result<Url> {
    let catalog = match catalog {
        None | Some("nixpkgs") => "base",
        Some(catalog) => catalog,
    };
    let mut url = floxhub_base_url.clone();
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("FloxHub URL '{floxhub_base_url}' cannot be a base"))?
        .pop_if_empty()
        .push("packages")
        .push(catalog)
        .extend(attr_path.split('/'));
    Ok(url)
}

/// The build's page on FloxHub, addressed by the full coordinate even when
/// its label shows only the base part.
pub fn build_page_url(
    floxhub_base_url: &Url,
    catalog: Option<&str>,
    attr_path: &str,
    coordinate: &BuildCoordinate,
) -> Result<Url> {
    let mut url = package_page_url(floxhub_base_url, catalog, attr_path)?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("FloxHub URL '{floxhub_base_url}' cannot be a base"))?
        .push("build")
        .push(&coordinate.label(None).to_string());
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinate() -> BuildCoordinate {
        BuildCoordinate::new(42, 2, 1078696)
    }

    /// The link keeps an on-premise base URL's path prefix and addresses a
    /// nested attribute path as separate segments. A base catalog build
    /// links by its full coordinate under `base`.
    #[test]
    fn build_page_url_for_custom_and_base_catalog_packages() {
        let hub = Url::parse("https://hub.flox.dev").unwrap();
        let on_prem = Url::parse("https://floxhub.example.com/hub/").unwrap();
        let urls = [
            build_page_url(&hub, Some("myorg"), "libfoo", &coordinate()),
            build_page_url(&on_prem, Some("myorg"), "python3/pip", &coordinate()),
            build_page_url(&hub, Some("nixpkgs"), "jq", &coordinate()),
        ]
        .map(|url| url.unwrap().to_string());
        assert_eq!(urls, [
            "https://hub.flox.dev/packages/myorg/libfoo/build/42.2.1078696",
            "https://floxhub.example.com/hub/packages/myorg/python3/pip/build/42.2.1078696",
            "https://hub.flox.dev/packages/base/jq/build/42.2.1078696",
        ]);
    }
}
