//! How the CLI names a build and links to it on FloxHub.

use std::fmt::{Display, Formatter};

use anyhow::Result;
use floxhub_client::BuildCoordinate;
use itertools::Itertools;
use url::Url;

/// A build's coordinate as people read it: the base revision count alone
/// when the build's source is the base catalog, `src.idx.base` otherwise.
pub fn short_label(coordinate: &BuildCoordinate, source_is_base_catalog: bool) -> String {
    if source_is_base_catalog {
        coordinate.base_rev_count.to_string()
    } else {
        full_label(coordinate)
    }
}

/// `src.idx.base`, which is how FloxHub addresses a build.
fn full_label(coordinate: &BuildCoordinate) -> String {
    let BuildCoordinate {
        src_rev_count,
        catalog_inputs_index,
        base_rev_count,
    } = coordinate;
    format!("{src_rev_count}.{catalog_inputs_index}.{base_rev_count}")
}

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
        let label = short_label(&self.coordinate, self.source_is_base_catalog);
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
/// [short_label] shows only its base part.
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
        .push(&full_label(coordinate));
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinate() -> BuildCoordinate {
        BuildCoordinate {
            src_rev_count: 42,
            catalog_inputs_index: 2,
            base_rev_count: 1078696,
        }
    }

    #[test]
    fn labels_show_the_base_part_for_base_catalog_sources() {
        assert_eq!(
            (
                short_label(&coordinate(), false),
                short_label(&coordinate(), true)
            ),
            ("42.2.1078696".to_string(), "1078696".to_string())
        );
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
