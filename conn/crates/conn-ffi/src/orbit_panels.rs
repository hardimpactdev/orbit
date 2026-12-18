//! Orbit web panels the iPhone may offer, projected from a profile's `panels` section.
//!
//! Mobile is an opt-in: a row reaches the phone only when it lists `mobile` in `platforms` and
//! carries the numeric `orbitProjectId` of its source Orbit Project. Legacy slug-only rows and
//! rows without platforms stay desktop-only.

use conn_orbit::{OrbitPanelDescriptor, OrbitPanelPlatform, OrbitProfileSettings};

/// One Orbit-hosted web panel the iPhone may offer.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitPanel {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    /// Route to load: the active preview route when one is set, else the default `url`.
    pub url: String,
    /// True when `url` is a preview route rather than the panel's default.
    pub preview_active: bool,
    /// API slug of the source Orbit Project, when the row names one.
    pub orbit_project: Option<String>,
    /// Numeric ID of the source Orbit Project.
    pub orbit_project_id: i64,
    pub needs_project: bool,
}

impl FfiOrbitPanel {
    fn eligible(panel: OrbitPanelDescriptor) -> Option<Self> {
        if !panel.supports_platform(OrbitPanelPlatform::Mobile) {
            return None;
        }
        Some(Self {
            url: panel.effective_url().to_owned(),
            preview_active: panel.is_preview_active(),
            orbit_project_id: panel.orbit_project_id?,
            id: panel.id,
            name: panel.name,
            icon: panel.icon,
            orbit_project: panel.orbit_project,
            needs_project: panel.needs_project,
        })
    }
}

/// The enabled Orbit panels of `settings` that opt in to mobile, in profile order. An unreadable
/// `panels` section yields none.
pub(crate) fn mobile_panels(settings: &OrbitProfileSettings) -> Vec<FfiOrbitPanel> {
    let Ok(Some(section)) = settings.profile_panels() else {
        return Vec::new();
    };
    section
        .orbit_descriptors()
        .into_iter()
        .filter_map(FfiOrbitPanel::eligible)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::*;

    fn settings(items: &Value) -> OrbitProfileSettings {
        let mut document = Map::new();
        document.insert("panels".to_owned(), json!({ "schema": 2, "items": items }));
        OrbitProfileSettings {
            profile_id: 7,
            version: 1,
            workspaces: Vec::new(),
            updated_at: "now".to_owned(),
            document,
            panels_json: None,
            sections: None,
        }
    }

    #[test]
    fn eligible_panels_project_only_mobile_opt_in_rows() {
        let settings = settings(&json!([
            { "id": "files", "driver": "builtin", "platforms": ["mobile"], "orbitProjectId": 3 },
            // Legacy slug-only row: desktop-only even though it lists mobile.
            { "id": "legacy", "driver": "orbit", "name": "Legacy", "url": "https://legacy.orbit",
              "orbitProject": "orbit", "platforms": ["desktop", "mobile"] },
            // A numeric ID without the opt-in stays desktop-only.
            { "id": "desk", "driver": "orbit", "name": "Desk", "url": "https://desk.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3 },
            { "id": "unknown", "driver": "orbit", "name": "Unknown", "url": "https://unknown.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "platforms": ["watch"] },
            { "id": "off", "driver": "orbit", "name": "Off", "url": "https://off.orbit",
              "enabled": false, "orbitProject": "orbit", "orbitProjectId": 3,
              "platforms": ["mobile"] },
            { "id": "tasks", "driver": "orbit", "name": "Tasks", "icon": "list",
              "url": "https://tasks.orbit", "previewUrl": "https://feat.tasks.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "needsProject": true,
              "platforms": ["desktop", "mobile"] },
            { "id": "phone", "driver": "orbit", "name": "Phone", "url": "https://phone.orbit",
              "orbitProject": "phone", "orbitProjectId": 9, "platforms": ["mobile"] }
        ]));

        assert_eq!(
            mobile_panels(&settings),
            [
                FfiOrbitPanel {
                    id: "tasks".to_owned(),
                    name: "Tasks".to_owned(),
                    icon: Some("list".to_owned()),
                    url: "https://feat.tasks.orbit".to_owned(),
                    preview_active: true,
                    orbit_project: Some("orbit".to_owned()),
                    orbit_project_id: 3,
                    needs_project: true,
                },
                FfiOrbitPanel {
                    id: "phone".to_owned(),
                    name: "Phone".to_owned(),
                    icon: None,
                    url: "https://phone.orbit".to_owned(),
                    preview_active: false,
                    orbit_project: Some("phone".to_owned()),
                    orbit_project_id: 9,
                    needs_project: false,
                },
            ]
        );
        let ffi: crate::FfiOrbitProfileSettings = settings.into();
        assert_eq!(ffi.mobile_panels.len(), 2);
    }

    #[test]
    fn profiles_without_a_readable_panels_section_offer_no_mobile_panels() {
        let mut empty = settings(&json!([]));
        assert!(mobile_panels(&empty).is_empty());
        empty.document.remove("panels");
        assert!(mobile_panels(&empty).is_empty());
        empty.document.insert("panels".to_owned(), json!("broken"));
        assert!(mobile_panels(&empty).is_empty());
    }
}
