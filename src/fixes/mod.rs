//! Loader-side compatibility fixes. Each fix exposes its behavior as plain
//! functions or rules and reuses the shared [`crate::network`] engine for any
//! HTTP request/response modification.
pub mod mcpe_228407;
pub mod persona_repair;

use std::path::Path;
use std::sync::Arc;

use crate::network::{Feature, Mode, Rule};

struct PersonaRepairFeature;

impl Feature for PersonaRepairFeature {
    fn scope(&self) -> &'static str {
        "fixes"
    }
    fn rules(&self) -> Vec<Rule> {
        let mut probe = Rule::new(
            "persona_piece_probe",
            "20ca2.playfabapi.com",
            "/Catalog/Search",
            "POST",
            Mode::CatalogProbe,
        );
        probe.capture_bytes = Some(65_536);
        let mut repair = Rule::new(
            "persona_appearance_repair",
            "*.franchise.minecraft-services.net",
            "/api/v1.0/appearance/retrieve",
            "GET",
            Mode::AppearanceRepair,
        );
        repair.ignore_query = true;
        vec![probe, repair]
    }
    fn rewrite_rule(
        &self,
        _base: &Path,
        rule: &Rule,
        request: &[u8],
        body: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        match rule.mode {
            Mode::AppearanceRepair => persona_repair::repair(body),
            Mode::CatalogProbe => {
                persona_repair::observe_catalog_search(request, body);
                Ok(None)
            }
            _ => Ok(None),
        }
    }
    fn prepare(&self) {
        persona_repair::load(crate::platform::utils::get_loader_directory().join("cache"));
    }
}

/// Built-in loader fix feature for the shared network engine (delisted
/// Persona piece auto-repair).
pub fn network_feature() -> Arc<dyn Feature> {
    Arc::new(PersonaRepairFeature)
}
