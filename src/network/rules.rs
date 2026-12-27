//! Loader HTTP rule model shared by every built-in network feature.
//! Rules are matched by host/path/method and executed by the network module
//! or by the feature that owns them; features never install their own hooks.
use serde::Deserialize;
use serde_json::Value;

fn default_limit() -> usize {
    4 * 1024 * 1024
}
fn default_method() -> String {
    "GET".into()
}
fn default_identity() -> String {
    "id".into()
}
fn default_enabled() -> bool {
    true
}
#[derive(Debug, Deserialize, Clone)]
pub struct DebugConfig {
    #[serde(default = "default_enabled")]
    pub verbose: bool,
    #[serde(default = "default_enabled")]
    pub response_shape: bool,
}
impl Default for DebugConfig {
    fn default() -> Self {
        Self {
            verbose: true,
            response_shape: true,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_limit")]
    pub max_capture_bytes: usize,
    #[serde(default)]
    pub debug: DebugConfig,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    AppendArray,
    AppearanceRepair,
    CatalogItem,
    CatalogProbe,
    ReplaceJson,
    PersonaProfile,
    InventoryProbe,
}

impl Mode {
    /// Modes whose response body is captured and possibly rewritten or
    /// observed by the network capture worker.
    pub fn captures_response(self) -> bool {
        matches!(
            self,
            Mode::AppendArray
                | Mode::PersonaProfile
                | Mode::InventoryProbe
                | Mode::AppearanceRepair
                | Mode::CatalogProbe
        )
    }

    /// Built-in network modes executed by the network module itself; all
    /// other modes are delegated to the owning feature.
    pub fn is_network_builtin(self) -> bool {
        matches!(self, Mode::AppearanceRepair | Mode::CatalogProbe)
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Rule {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub host: String,
    pub path: String,
    #[serde(default = "default_method")]
    pub method: String,
    pub mode: Mode,
    #[serde(default)]
    pub pointer: String,
    #[serde(default)]
    pub file: String,
    #[serde(default = "default_identity")]
    pub identity_key: String,
    #[serde(default)]
    pub catalog_directory: String,
    /// Optional local-only UI projection of official cape ownership.
    /// This never produces entitlement receipts or mutates the inventory API.
    #[serde(default)]
    pub official_preview_ids: String,
    /// Only use ZIPs in capes/; completely ignore old Cosmos overrides/catalog.
    #[serde(default)]
    pub local_only: bool,
    /// Response capture limit for this rule; defaults to `max_capture_bytes`.
    #[serde(default)]
    pub capture_bytes: Option<usize>,
    /// Match the request path before its `?query` (store pages always do).
    #[serde(default)]
    pub ignore_query: bool,
    /// Owning feature index (0 = the network module's own rules). Assigned
    /// when the rule tables are merged; never read from configuration.
    #[serde(skip)]
    pub owner: usize,
}

impl Rule {
    pub fn new(name: &str, host: &str, path: &str, method: &str, mode: Mode) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            host: host.into(),
            path: path.into(),
            method: method.into(),
            mode,
            pointer: String::new(),
            file: String::new(),
            identity_key: default_identity(),
            catalog_directory: String::new(),
            official_preview_ids: String::new(),
            local_only: true,
            capture_bytes: None,
            ignore_query: false,
            owner: 0,
        }
    }
}

impl Config {
    pub fn observe_rule(&self, host: &str, path: &str, method: &str) -> Option<Rule> {
        if !self.enabled {
            return None;
        }
        self.rules
            .iter()
            .find(|r| {
                let path_matches = r.path == path
                    || ((r.ignore_query
                        || r.host
                            .eq_ignore_ascii_case("store.mktpl.minecraft-services.net"))
                        && !r.path.contains('?')
                        && path.split('?').next().is_some_and(|p| p == r.path));
                let host_matches = r.host.eq_ignore_ascii_case(host)
                    || r.host.strip_prefix("*.").is_some_and(|suffix| {
                        host.to_ascii_lowercase()
                            .ends_with(&format!(".{}", suffix.to_ascii_lowercase()))
                    });
                host_matches
                    && path_matches
                    && r.method
                        .split(',')
                        .any(|m| m.trim().eq_ignore_ascii_case(method))
            })
            .cloned()
    }
    pub fn match_rule(&self, host: &str, path: &str, method: &str) -> Option<Rule> {
        self.observe_rule(host, path, method)
            .filter(|rule| rule.enabled)
    }
}

/// Redacted diagnostics for POST /Catalog/GetPublishedItem. Never logs the
/// item ID or the body, only its structural state.
fn id_from_object<'a>(object: &'a serde_json::Map<String, Value>) -> Option<&'a str> {
    // Cosmos uses case-insensitive System.Text.Json deserialization.
    // Do not scan unrelated UUID-like values, such as user or session IDs.
    object
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("itemid"))
        .or_else(|| object.iter().find(|(k, _)| k.eq_ignore_ascii_case("id")))
        .and_then(|(_, v)| v.as_str())
}

pub fn catalog_id(body: &[u8]) -> Result<String, &'static str> {
    if body.is_empty() {
        return Err("empty_body");
    }
    let request: Value = serde_json::from_slice(body).map_err(|_| "invalid_json")?;
    let root = request.as_object().ok_or("not_object")?;
    let id = id_from_object(root)
        .or_else(|| {
            ["Item", "Request", "Data", "Payload"]
                .iter()
                .find_map(|key| {
                    root.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(key))
                        .and_then(|(_, v)| v.as_object())
                        .and_then(id_from_object)
                })
        })
        .ok_or("missing_itemid")?;
    if !is_uuid(id) {
        return Err("invalid_itemid");
    }
    Ok(id.to_owned())
}

/// Redacted POST classification; never logs requested item UUID or payload.
pub fn catalog_request_state(body: &[u8]) -> &'static str {
    match catalog_id(body) {
        Ok(_) => "valid_itemid",
        Err(reason) => reason,
    }
}


pub fn is_uuid(v: &str) -> bool {
    v.len() == 36
        && v.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_accepts_cosmos_case_insensitive_id_and_nested_schemas() {
        let uuid = "5bba5540-377b-4ec2-9633-4551c4e82e37";
        for data in [
            format!(r#"{{"ItemId":"{uuid}"}}"#),
            format!(r#"{{"ITEMID":"{uuid}"}}"#),
            format!(r#"{{"Id":"{uuid}"}}"#),
            format!(r#"{{"Item":{{"Id":"{uuid}"}}}}"#),
            format!(r#"{{"request":{{"itemId":"{uuid}"}}}}"#),
        ] {
            assert_eq!(catalog_id(data.as_bytes()).unwrap(), uuid);
        }
        assert_eq!(
            catalog_id(br#"{"token":"5bba5540-377b-4ec2-9633-4551c4e82e37"}"#),
            Err("missing_itemid")
        );
        assert_eq!(catalog_id(br#"{"itemid":"bad"}"#), Err("invalid_itemid"));
    }
    #[test]
    fn debug_defaults_enabled_and_can_be_disabled() {
        let c: Config = serde_json::from_str(r#"{"rules":[]}"#).unwrap();
        assert!(c.debug.verbose && c.debug.response_shape);
        let d: Config =
            serde_json::from_str(r#"{"debug":{"verbose":false,"response_shape":false}}"#).unwrap();
        assert!(!d.debug.verbose && !d.debug.response_shape);
    }
    #[test]
    fn catalog_request_state_is_redacted_and_classifies_body() {
        assert_eq!(catalog_request_state(b""), "empty_body");
        assert_eq!(catalog_request_state(b"bad"), "invalid_json");
        assert_eq!(catalog_request_state(br#"{}"#), "missing_itemid");
        assert_eq!(
            catalog_request_state(br#"{"itemid":"oops"}"#),
            "invalid_itemid"
        );
        assert_eq!(
            catalog_request_state(br#"{"itemid":"5bba5540-377b-4ec2-9633-4551c4e82e37"}"#),
            "valid_itemid"
        );
    }
    #[test]
    fn path_and_host_are_exact_and_catalog_id_is_validated() {
        let c: Config = serde_json::from_str(r#"{"rules":[{"name":"x","host":"store.example","path":"/p","mode":"append_array","pointer":"/items","file":"items.json"}]}"#).unwrap();
        assert!(c.match_rule("STORE.EXAMPLE", "/p", "GET").is_some());
        assert!(c.match_rule("store.example.evil", "/p", "GET").is_none());
        assert!(c.match_rule("store.example", "/p?q=1", "GET").is_none());
        let market:Config=serde_json::from_str(r#"{"rules":[{"name":"capes","host":"store.mktpl.minecraft-services.net","path":"/api/v2.0/layout/pages/DressingRoom_Capes","mode":"append_array","file":"x"}]}"#).unwrap();
        assert!(
            market
                .match_rule(
                    "store.mktpl.minecraft-services.net",
                    "/api/v2.0/layout/pages/DressingRoom_Capes?lang=en-US",
                    "GET"
                )
                .is_some()
        );
        let both:Config=serde_json::from_str(r#"{"rules":[{"name":"capes","host":"store.mktpl.minecraft-services.net","path":"/api/v2.0/layout/pages/DressingRoom_Capes","method":"GET,POST","mode":"append_array","file":"x"}]}"#).unwrap();
        assert!(
            both.match_rule(
                "store.mktpl.minecraft-services.net",
                "/api/v2.0/layout/pages/DressingRoom_Capes",
                "POST"
            )
            .is_some()
        );
        assert!(
            both.match_rule(
                "store.mktpl.minecraft-services.net",
                "/api/v2.0/layout/pages/DressingRoom_Capes",
                "GET"
            )
            .is_some()
        );
        assert!(
            both.match_rule(
                "store.mktpl.minecraft-services.net",
                "/api/v2.0/layout/pages/DressingRoom_Capes",
                "PUT"
            )
            .is_none()
        );
        assert!(is_uuid("5bba5540-377b-4ec2-9633-4551c4e82e37"));
        assert!(!is_uuid("../.."));
    }
    #[test]
    fn ignore_query_opt_in_and_wildcard_host_support() {
        let mut rule = Rule::new(
            "repair",
            "*.franchise.minecraft-services.net",
            "/api/v1.0/appearance/retrieve",
            "GET",
            Mode::AppearanceRepair,
        );
        let cfg = Config { enabled: true, max_capture_bytes: 4096, debug: DebugConfig::default(), rules: vec![rule.clone()] };
        assert!(cfg.match_rule("persona-secondary.franchise.minecraft-services.net", "/api/v1.0/appearance/retrieve?profilenames=a", "GET").is_none());
        rule.ignore_query = true;
        let cfg = Config { enabled: true, max_capture_bytes: 4096, debug: DebugConfig::default(), rules: vec![rule] };
        assert!(cfg.match_rule("persona-secondary.franchise.minecraft-services.net", "/api/v1.0/appearance/retrieve?profilenames=a", "GET").is_some());
        assert!(cfg.match_rule("persona-secondary.franchise.minecraft-services.net.evil", "/api/v1.0/appearance/retrieve?profilenames=a", "GET").is_none());
        assert!(Mode::AppearanceRepair.captures_response());
        assert!(Mode::CatalogProbe.captures_response());
        assert!(!Mode::CatalogItem.captures_response());
    }
}
