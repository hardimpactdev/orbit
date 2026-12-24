use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(super) enum Registry {
    Formula,
    Cask,
    Npm,
    Mas,
    Cargo,
    Composer,
}

impl Registry {
    pub fn for_manager(manager: &str) -> Option<Self> {
        Some(match manager {
            "brew" => Self::Formula,
            "brew-cask" => Self::Cask,
            "vp" | "bun" | "pnpm" | "npm" => Self::Npm,
            "mas" => Self::Mas,
            "cargo" => Self::Cargo,
            "composer" => Self::Composer,
            _ => return None,
        })
    }

    pub fn local(self) -> bool {
        matches!(self, Self::Formula | Self::Cask)
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct Package {
    pub package: String,
    pub name: String,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub version: Option<String>,
    pub warnings: Vec<String>,
    #[serde(skip)]
    pub search_text: String,
}

fn homepage(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

impl Package {
    fn new(
        package: String,
        name: Option<&str>,
        description: Option<&str>,
        site: Option<&str>,
        version: Option<&str>,
    ) -> Self {
        let name = name.unwrap_or(&package).trim().to_owned();
        let description = description.map(|text| text.chars().take(500).collect::<String>());
        let search_text = format!(
            "{package}\n{name}\n{}",
            description.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        Self {
            package,
            name,
            description,
            homepage: site.and_then(homepage),
            version: version.map(str::to_owned),
            warnings: vec![],
            search_text,
        }
    }

    pub fn site_key(&self) -> Option<String> {
        let site = self.homepage.as_deref()?.split_once("://")?.1;
        let key = site
            .strip_prefix("www.")
            .unwrap_or(site)
            .trim_end_matches('/')
            .trim_end_matches(".git");
        if matches!(
            key,
            "github.com"
                | "gitlab.com"
                | "bitbucket.org"
                | "codeberg.org"
                | "npmjs.com"
                | "crates.io"
                | "packagist.org"
                | "apps.apple.com"
                | "sourceforge.net"
        ) {
            return None;
        }
        Some(key.to_lowercase())
    }
}

// Skip bottle, artifact and dependency payloads when reading the full indexes.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Brew {
    token: Option<String>,
    name: Value,
    desc: Option<String>,
    homepage: Option<String>,
    versions: Value,
    version: Option<String>,
    deprecated: bool,
    disabled: bool,
    depends_on: Value,
    requirements: Vec<Value>,
}

impl Brew {
    fn into_package(self, registry: Registry) -> Option<Package> {
        let mut package = if registry == Registry::Formula {
            Package::new(
                self.name.as_str()?.into(),
                None,
                self.desc.as_deref(),
                self.homepage.as_deref(),
                self.versions["stable"].as_str(),
            )
        } else {
            Package::new(
                self.token?,
                self.name[0].as_str(),
                self.desc.as_deref(),
                self.homepage.as_deref(),
                self.version.as_deref(),
            )
        };
        if self.deprecated {
            package.warnings.push("Deprecated by Homebrew".into());
        }
        if self.disabled {
            package.warnings.push("Disabled by Homebrew".into());
        }
        // The inventory reports no macOS product version or CPU. Surface the
        // upstream constraints without asserting a mismatch on this node.
        for (key, label) in [("macos", "macOS"), ("arch", "architecture")] {
            let requirement = &self.depends_on[key];
            if !requirement.is_null() {
                package
                    .warnings
                    .push(format!("Requires {label} {requirement}"));
            }
            for rule in self.requirements.iter().filter(|r| r["name"] == key) {
                package.warnings.push(
                    format!(
                        "Requires {label} {} {}",
                        rule["comparator"].as_str().unwrap_or_default(),
                        rule["version"].as_str().unwrap_or_default()
                    )
                    .trim()
                    .into(),
                );
            }
        }
        Some(package)
    }
}

fn remote(registry: Registry, item: &Value) -> Option<Package> {
    let text = |key: &str| item[key].as_str();
    Some(match registry {
        Registry::Npm => {
            let p = &item["package"];
            Package::new(
                p["name"].as_str()?.into(),
                None,
                p["description"].as_str(),
                p["links"]["homepage"]
                    .as_str()
                    .or_else(|| p["links"]["repository"].as_str()),
                p["version"].as_str(),
            )
        }
        Registry::Mas => Package::new(
            item["trackId"].as_u64()?.to_string(),
            Some(text("trackName")?),
            text("description"),
            text("sellerUrl"),
            text("version"),
        ),
        Registry::Cargo => Package::new(
            text("name")?.into(),
            None,
            text("description"),
            text("homepage").or_else(|| text("repository")),
            text("max_stable_version").or_else(|| text("max_version")),
        ),
        Registry::Composer => Package::new(
            text("name")?.into(),
            None,
            text("description"),
            text("homepage").or_else(|| text("repository")),
            None,
        ),
        _ => return None,
    })
}

pub(super) fn decode(registry: Registry, bytes: &[u8]) -> Result<Vec<Package>, ()> {
    if registry.local() {
        let records: Vec<Brew> = serde_json::from_slice(bytes).map_err(|_| ())?;
        let packages: Vec<_> = records
            .into_iter()
            .filter_map(|record| record.into_package(registry))
            .collect();
        // An empty Homebrew index must never replace a good snapshot.
        return if packages.is_empty() {
            Err(())
        } else {
            Ok(packages)
        };
    }
    let payload: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    let key = match registry {
        Registry::Npm => "objects",
        Registry::Cargo => "crates",
        _ => "results",
    };
    let rows = payload[key].as_array().ok_or(())?;
    let packages: Vec<_> = rows
        .iter()
        .filter_map(|row| remote(registry, row))
        .take(100)
        .collect();
    if !rows.is_empty() && packages.is_empty() {
        Err(())
    } else {
        Ok(packages)
    }
}
