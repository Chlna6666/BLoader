//! Cosmos-compatible DressingRoom_Capes sections, derived from the live page
//! instead of replacing its complete layout or maintaining a second catalog.
//! Existing official/owned rows and entitlement fields are never removed.
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SectionStats {
    pub official: usize,
    pub community: usize,
    pub local: usize,
    pub ownership_projected: usize,
}
impl SectionStats {
    pub fn changed(&self) -> bool {
        self.official + self.community + self.local + self.ownership_projected > 0
    }
}
fn official_creator(item: &Value) -> bool {
    matches!(
        item.get("creatorName").and_then(Value::as_str),
        Some("Minecraft" | "Minecraft Dungeons" | "Minecraft Dungeons II")
    )
}
fn item_components(row: &Value) -> Option<&Vec<Value>> {
    row.get("components")?.as_array()
}
pub(super) fn prototype_row(rows: &[Value]) -> Option<(usize, &Value)> {
    let mut grid_fallback = None;
    let mut store_preferred = None;
    let mut store_fallback = None;
    for (index, row) in rows.iter().enumerate() {
        let kind = row.get("controlId").and_then(Value::as_str);
        if !matches!(kind, Some("GridList" | "StoreRow")) {
            continue;
        }
        let Some(parts) = item_components(row) else { continue };
        let (mut header, mut list, mut unlinked, mut array) = (false, false, false, false);
        for c in parts {
            match c.get("type").and_then(Value::as_str) {
                Some("headerComp") => header = true,
                Some("itemListComp") => {
                    list = true;
                    unlinked |= c.get("linksTo").is_none();
                    array |= c.get("items").and_then(Value::as_array).is_some();
                }
                _ => {}
            }
        }
        if kind == Some("GridList") && header && list {
            if unlinked {
                return Some((index, row));
            }
            grid_fallback.get_or_insert((index, row));
        } else if kind == Some("StoreRow") && array {
            store_fallback.get_or_insert((index, row));
            if unlinked {
                store_preferred.get_or_insert((index, row));
            }
        }
    }
    grid_fallback.or(store_preferred).or(store_fallback)
}
pub(super) fn build_row(prototype: &Value, title: &str, items: Vec<Value>) -> Result<Value, String> {
    let original_components = item_components(prototype)
        .ok_or("cape section template is missing components")?;
    // Copy only native controls and fields that survive this projection.
    // Existing item lists can be large and are replaced below, not retained.
    let original = prototype.as_object()
        .ok_or("cape section template is missing components")?;
    let mut row = Value::Object(original.iter().map(|(key, value)| {
        (key.clone(), if key == "components" { Value::Null } else { value.clone() })
    }).collect());
    let mut components: Vec<Value> = original_components.iter().filter_map(|c| {
        match c.get("type").and_then(Value::as_str) {
            Some("headerComp" | "dispPreviewPieceComp") => Some(c.clone()),
            Some("itemListComp") => Some(Value::Object(c.as_object()?.iter().map(|(key, value)| {
                (key.clone(), if key == "items" { Value::Null } else { value.clone() })
            }).collect())),
            _ => None,
        }
    }).collect();
    // StoreRow often provides only itemListComp. Add a native-style header
    // to the cloned row so the user can find the local imports distinctly.
    if !components.iter().any(|c| c.get("type").and_then(Value::as_str) == Some("headerComp")) {
        components.insert(0, json!({
            "type": "headerComp",
            "text": {"value": title, "replacements": []}
        }));
    }
    let n = items.len();
    let mut lists_remaining = components.iter().filter(|c|
        c.get("type").and_then(Value::as_str) == Some("itemListComp")).count();
    let mut items = items;
    for c in &mut components {
        match c.get("type").and_then(Value::as_str) {
            Some("headerComp") => {
                let obj = c
                    .get_mut("text")
                    .and_then(Value::as_object_mut)
                    .ok_or("cape section header has no text")?;
                obj.insert("value".into(), Value::String(format!("{title} ({n})")));
                obj.insert("replacements".into(), json!([]));
            }
            Some("itemListComp") => {
                let obj = c.as_object_mut().ok_or("item list is not object")?;
                obj.remove("linksTo");
                obj.remove("linksToInfo");
                lists_remaining -= 1;
                let values = if lists_remaining == 0 {
                    std::mem::take(&mut items)
                } else {
                    items.clone()
                };
                obj.insert("items".into(), Value::Array(values));
                obj.insert("totalItems".into(), Value::from(n));
                if let Some(config) = obj
                    .get_mut("customStoreRowConfiguration")
                    .and_then(Value::as_object_mut)
                {
                    config.insert("maxOffers".into(), Value::from(n));
                    if config.get("visibleOffersPerRow").and_then(Value::as_u64) == Some(0) {
                        config.insert("visibleOffersPerRow".into(), Value::from(6));
                    }
                }
            }
            _ => {}
        }
    }
    row["components"] = Value::Array(components);
    Ok(row)
}
fn project_official(item: &mut Value, identity_key: &str, allowlist: &HashSet<String>) -> bool {
    let Some(id) = item.get(identity_key).and_then(Value::as_str) else {
        return false;
    };
    if !allowlist.contains(&id.to_ascii_lowercase())
        || !official_creator(item)
        || item.get("pieceType").and_then(Value::as_str) != Some("persona_capes")
        || item.get("ownership").and_then(Value::as_str) == Some("Purchased")
    {
        return false;
    }
    if let Some(obj) = item.as_object_mut() {
        obj.insert("ownership".into(), Value::String("Purchased".into()));
        return true;
    }
    false
}
/// Appends a small number of new sections while keeping every original row.
/// Does not set item entitlements unless the caller supplies an explicit,
/// previously enabled official-preview allowlist.
pub fn inject(
    root: &mut Value,
    imported: &[Value],
    local: &[Value],
    allowlist: &HashSet<String>,
    identity_key: &str,
) -> Result<SectionStats, String> {
    inject_with_community(root, imported, local, allowlist, identity_key, &[])
}

pub fn inject_with_community(
    root: &mut Value,
    imported: &[Value],
    local: &[Value],
    allowlist: &HashSet<String>,
    identity_key: &str,
    community_items: &[Value],
) -> Result<SectionStats, String> {
    let rows = root
        .pointer_mut("/result/layout/0/rows")
        .and_then(Value::as_array_mut)
        .ok_or("cape page has no result.layout[0].rows")?;
    let mut seen = HashSet::new();
    let mut stats = SectionStats::default();
    for row in rows.iter_mut() {
        if let Some(components) = row.get_mut("components").and_then(Value::as_array_mut) {
            for comp in components {
                if comp.get("type").and_then(Value::as_str) != Some("itemListComp") {
                    continue;
                }
                if let Some(items) = comp.get_mut("items").and_then(Value::as_array_mut) {
                    for item in items {
                        if let Some(id) = item.get(identity_key).and_then(Value::as_str) {
                            seen.insert(id.to_ascii_lowercase());
                        }
                        if project_official(item, identity_key, allowlist) {
                            stats.ownership_projected += 1;
                        }
                    }
                }
            }
        }
    }
    let mut local_new = Vec::new();
    let mut official_new = Vec::new();
    let mut community_new = Vec::new();
    // Give user-created resources priority over an accidental duplicate
    // from a legacy Cosmos item file.
    for (entry, is_local) in local
        .iter()
        .map(|x| (x, true))
        .chain(imported.iter().map(|x| (x, false)))
    {
        let id = entry
            .get(identity_key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("cape item missing {identity_key} string"))?;
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let mut copy = entry.clone();
        if project_official(&mut copy, identity_key, allowlist) {
            stats.ownership_projected += 1;
        }
        if is_local {
            local_new.push(copy)
        } else if official_creator(&copy) {
            official_new.push(copy)
        } else {
            community_new.push(copy)
        }
    }
    // A single native cape section, identical to the local-cape section:
    // never synthesize pack tiles, pages, thumbnails or navigation links.
    // Prefer local and existing owned items when identities overlap.
    for item in community_items {
        let id = item.get(identity_key).and_then(Value::as_str)
            .ok_or_else(|| format!("community cape missing {identity_key} string"))?;
        if seen.insert(id.to_ascii_lowercase()) {
            community_new.push(item.clone());
        }
    }
    stats.official = official_new.len();
    stats.community = community_new.len();
    stats.local = local_new.len();
    if stats.official + stats.community + stats.local == 0 {
        return Ok(stats);
    }
    // The game's cape UI can change between a GridList and a plain
    // StoreRow/itemListComp layout. Do not discard already-scanned local capes
    // solely because the row wrapper does not match an older Cosmos fixture.
    // In that case, append the new entries to an existing item list in place,
    // keeping every original item, receipt, and ownership field unchanged.
    let Some((template_index, template)) = prototype_row(rows) else {
        let new_count = official_new.len() + community_new.len() + local_new.len();
        let Some(component) = rows.iter_mut()
            .filter_map(|row| row.get_mut("components").and_then(Value::as_array_mut))
            .flat_map(|components| components.iter_mut())
            .find(|component| {
                component.get("type").and_then(Value::as_str) == Some("itemListComp")
                    && component.get("items").and_then(Value::as_array).is_some()
            })
        else {
            return Err("cape page has no compatible itemListComp; local items not injected".into());
        };
        let Some(component_map) = component.as_object_mut() else {
            return Err("cape itemListComp is not an object".into());
        };
        let Some(items) = component_map.get_mut("items").and_then(Value::as_array_mut) else {
            return Err("cape itemListComp items is not an array".into());
        };
        items.extend(official_new);
        items.extend(community_new);
        items.extend(local_new);
        let total = items.len();
        let previous = component_map.get("totalItems").and_then(Value::as_u64).unwrap_or(0);
        component_map.insert("totalItems".into(), Value::from(previous.max(total as u64)));
        if let Some(options) = component_map.get_mut("customStoreRowConfiguration")
            .and_then(Value::as_object_mut)
        {
            let max = options.get("maxOffers").and_then(Value::as_u64).unwrap_or(0);
            options.insert("maxOffers".into(), Value::from(max.max(total as u64)));
        }
        debug_assert!(new_count > 0);
        return Ok(stats);
    };
    let divider = rows
        .iter()
        .find(|row| row.get("controlId").and_then(Value::as_str) == Some("VerticalLineDivider"))
        .cloned();
    let anchor = template_index + 1;
    let categories = [
        ("cosmetics.capes.section.official_catalog", official_new),
        ("cosmetics.capes.section.community", community_new),
        ("cosmetics.capes.section.local", local_new),
    ];
    let mut new_rows = Vec::new();
    for (title_key, items) in categories {
        if items.is_empty() {
            continue;
        }
        if let Some(divider) = &divider {
            new_rows.push(divider.clone());
        }
        let title = crate::platform::i18n::tr(title_key);
        // Clone the same native layout template as the local cape list.
        // A synthetic StoreRow/card has no valid equip navigation here.
        new_rows.push(build_row(template, &title, items)?);
    }
    rows.splice(anchor..anchor, new_rows);
    Ok(stats)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Value {
        json!({"result":{"layout":[{"rows":[
            {"controlId":"GridList","components":[
                {"type":"headerComp","text":{"value":"Owned","replacements":["cape"]}},
                {"type":"itemListComp","linksTo":"MultiItemPage_Inventory",
                 "items":[{"id":"owned","ownership":"Purchased","receipt":"real"}],
                 "totalItems":1,"customStoreRowConfiguration":{"maxOffers":1,"visibleOffersPerRow":0}},
                {"type":"dispPreviewPieceComp"},{"type":"personaDefaultButtonComp"}
            ]},
            {"controlId":"VerticalLineDivider","components":[{"type":"textureComp"}]}
        ]}]}})
    }
    #[test]
    fn prototype_selection_preserves_grid_and_store_priority() {
        let grid = json!({"controlId":"GridList","components":[
            {"type":"headerComp"}, {"type":"itemListComp","linksTo":"Inventory"}
        ]});
        let grid_preferred = json!({"controlId":"GridList","components":[
            {"type":"headerComp"}, {"type":"itemListComp"}
        ]});
        let store_linked = json!({"controlId":"StoreRow","components":[
            {"type":"itemListComp","items":[],"linksTo":"Inventory"}
        ]});
        // Existing behavior allows a second item list without linksTo to
        // qualify the StoreRow even when its array is in the linked list.
        let store_preferred = json!({"controlId":"StoreRow","components":[
            {"type":"itemListComp","items":[],"linksTo":"Inventory"},
            {"type":"itemListComp"}
        ]});
        let rows = [store_linked.clone(), store_preferred.clone(), grid.clone(),
            grid_preferred.clone(), grid_preferred];
        assert_eq!(prototype_row(&rows).map(|(i, _)| i), Some(3));
        assert_eq!(prototype_row(&rows[..3]).map(|(i, _)| i), Some(2));
        assert_eq!(prototype_row(&rows[..2]).map(|(i, _)| i), Some(1));
        assert_eq!(prototype_row(&rows[..1]).map(|(i, _)| i), Some(0));
        assert!(prototype_row(&[json!({"controlId":"GridList","components":[]})]).is_none());
    }

    #[test]
    fn row_projection_preserves_fields_and_replaces_all_lists_without_mutating_template() {
        let row = json!({"controlId":"GridList","metadata":{"custom":"keep"},"components":[
            {"type":"headerComp","text":{"value":"Original","replacements":["old"]},"keep":7},
            {"type":"itemListComp","items":[{"id":"previous"}],"linksTo":"Inventory",
                "linksToInfo":{"old":true},"customStoreRowConfiguration":{"visibleOffersPerRow":0}},
            {"type":"buttonComp","text":"discard"},
            {"type":"dispPreviewPieceComp","custom":"keep"},
            {"type":"itemListComp","items":[{"id":"other"}],"marker":"preserved"}
        ]});
        let original = row.clone();
        let replacement = vec![json!({"id":"fresh","custom":"same"})];
        let built = build_row(&row, "Local", replacement.clone()).unwrap();
        assert_eq!(row, original);
        assert_eq!(built["metadata"], row["metadata"]);
        let comps = built["components"].as_array().unwrap();
        assert_eq!(comps.len(), 4);
        assert_eq!(comps[0]["text"]["value"], "Local (1)");
        assert_eq!(comps[0]["text"]["replacements"], json!([]));
        assert_eq!(comps[0]["keep"], 7);
        assert_eq!(comps[1]["items"], json!(replacement));
        assert_eq!(comps[1]["customStoreRowConfiguration"]["visibleOffersPerRow"], 6);
        assert_eq!(comps[1]["customStoreRowConfiguration"]["maxOffers"], 1);
        assert!(comps[1].get("linksTo").is_none());
        assert!(comps[1].get("linksToInfo").is_none());
        assert_eq!(comps[2], row["components"][3]);
        assert_eq!(comps[3]["items"], json!(replacement));
        assert_eq!(comps[3]["marker"], "preserved");
    }

    #[test]
    fn distinct_official_community_local_rows_keep_owned_original() {
        let mut root = fixture();
        let official = json!({"id":"official","creatorName":"Minecraft",
            "pieceType":"persona_capes","ownership":"NotOwned"});
        let community = json!({"id":"community","creatorName":"BionicBen",
            "pieceType":"persona_capes","ownership":"NotOwned"});
        let local = json!({"id":"local","creatorName":"Player",
            "pieceType":"persona_capes","ownership":"Purchased"});
        let stats = inject(
            &mut root,
            &[official, community.clone(), community],
            &[local],
            &HashSet::new(),
            "id",
        )
        .unwrap();
        assert_eq!(
            stats,
            SectionStats {
                official: 1,
                community: 1,
                local: 1,
                ownership_projected: 0
            }
        );
        let rows = root
            .pointer("/result/layout/0/rows")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 8);
        let original = &rows[0]["components"][1];
        assert_eq!(original["items"][0]["receipt"], "real");
        assert_eq!(original["linksTo"], "MultiItemPage_Inventory");
        let sections: Vec<_> = rows
            .iter()
            .filter_map(|r| r.get("components"))
            .filter_map(Value::as_array)
            .filter(|comps| {
                comps
                    .iter()
                    .any(|c| c.get("type").and_then(Value::as_str) == Some("itemListComp"))
            })
            .collect();
        assert_eq!(sections.len(), 4);
        let section_keys = [
            "cosmetics.capes.section.official_catalog",
            "cosmetics.capes.section.community",
            "cosmetics.capes.section.local",
        ];
        for (comp, key) in sections.iter().skip(1).zip(section_keys) {
            let header = comp
                .iter()
                .find(|c| c.get("type") == Some(&json!("headerComp")))
                .unwrap();
            let items = comp
                .iter()
                .find(|c| c.get("type") == Some(&json!("itemListComp")))
                .unwrap();
            let title = crate::platform::i18n::tr(key);
            assert_eq!(header["text"]["value"], format!("{title} (1)"));
            assert!(items.get("linksTo").is_none());
            assert_eq!(items["totalItems"], 1);
        }
        assert_eq!(sections[1][1]["items"][0]["ownership"], "NotOwned");
        assert_eq!(sections[3][1]["items"][0]["ownership"], "Purchased");
        // Repeat injection must never re-register duplicate capes.
        let second = inject(
            &mut root,
            &[json!({"id":"official","creatorName":"Minecraft"})],
            &[json!({"id":"local","creatorName":"Player"})],
            &HashSet::new(),
            "id",
        )
        .unwrap();
        assert!(!second.changed());
    }
    #[test]
    fn local_capes_still_appear_when_game_uses_store_row_instead_of_grid_list() {
        let mut root = json!({"result":{"layout":[{"rows":[
            {"controlId":"StoreRow","components":[
                {"type":"itemListComp","items":[{"id":"owned","ownership":"Purchased","receipt":"real"}],
                 "totalItems":1,"customStoreRowConfiguration":{"maxOffers":1}}
            ]}
        ]}]}});
        let local = json!({"id":"local-import","creatorName":"Local","ownership":"NotOwned",
            "pieceType":"persona_capes"});
        let stats = inject(&mut root, &[], &[local], &HashSet::new(), "id").unwrap();
        assert_eq!(stats.local, 1);
        let rows = root["result"]["layout"][0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "local capes need a distinct StoreRow");
        let original = &rows[0]["components"][0];
        assert_eq!(original["items"].as_array().unwrap().len(), 1);
        assert_eq!(original["items"][0]["receipt"], "real");
        let components = rows[1]["components"].as_array().unwrap();
        let header = components.iter().find(|c| c["type"] == "headerComp").unwrap();
        let title = crate::platform::i18n::tr("cosmetics.capes.section.local");
        assert_eq!(header["text"]["value"], format!("{title} (1)"));
        let local_list = components.iter().find(|c| c["type"] == "itemListComp").unwrap();
        assert_eq!(local_list["items"].as_array().unwrap().len(), 1);
        assert_eq!(local_list["items"][0]["id"], "local-import");
        assert_eq!(local_list["totalItems"], 1);
        assert_eq!(local_list["customStoreRowConfiguration"]["maxOffers"], 1);
        let repeat = inject(&mut root, &[], &[json!({"id":"local-import"})], &HashSet::new(), "id").unwrap();
        assert!(!repeat.changed());
    }

    #[test]
    fn community_capes_are_equippable_items_in_one_native_section() {
        let mut root = fixture();
        let community = vec![
            json!({"id":"cape-a","title":"First","ownership":"Purchased","creatorName":"A"}),
            json!({"id":"cape-b","title":"Second","ownership":"Purchased","creatorName":"B"}),
            json!({"id":"cape-c","title":"Third","ownership":"Purchased","creatorName":"C"}),
            json!({"id":"local","title":"Duplicate","ownership":"Purchased","creatorName":"D"}),
        ];
        let stats = inject_with_community(
            &mut root, &[], &[json!({"id":"local","ownership":"Purchased"})],
            &HashSet::new(), "id", &community,
        ).unwrap();
        assert_eq!(stats.local, 1);
        assert_eq!(stats.community, 3);
        let rows = root["result"]["layout"][0]["rows"].as_array().unwrap();
        let sections: Vec<_> = rows.iter()
            .filter(|row| row["controlId"] == "GridList")
            .filter_map(|row| row.get("components").and_then(Value::as_array))
            .filter(|parts| parts.iter().any(|part| part["type"] == "headerComp"))
            .collect();
        assert_eq!(sections.len(), 3); // owned, community, local
        let remote = sections[1].iter().find(|part| part["type"] == "itemListComp").unwrap();
        assert_eq!(remote["totalItems"], 3);
        assert_eq!(remote["customStoreRowConfiguration"]["maxOffers"], 3);
        let items = remote["items"].as_array().unwrap();
        assert_eq!(items.iter().map(|v| v["id"].as_str().unwrap()).collect::<Vec<_>>(),
                   vec!["cape-a", "cape-b", "cape-c"]);
        assert!(items.iter().all(|item| item["ownership"] == "Purchased"
             && item.get("linksTo").is_none() && item.get("linksToInfo").is_none()));
        assert_eq!(rows.iter().filter(|r| r["controlId"] == "StoreRow").count(), 0);
        let local = sections[2].iter().find(|part| part["type"] == "itemListComp").unwrap();
        assert_eq!(local["items"][0]["id"], "local");
    }

    #[test]
    fn community_large_collection_does_not_create_pack_navigation() {
        let mut root = fixture();
        let remote: Vec<_> = (0..32).map(|i| json!({
            "id": format!("remote-{i}"), "ownership": "Purchased",
            "pieceType": "persona_capes", "title": format!("Cape {i}")
        })).collect();
        let stats = inject_with_community(
            &mut root, &[], &[], &HashSet::new(), "id", &remote,
        ).unwrap();
        assert_eq!(stats.community, 32);
        let rows = root["result"]["layout"][0]["rows"].as_array().unwrap();
        assert_eq!(rows.iter().filter(|row| row["controlId"] == "GridList").count(), 2);
        let section = rows.iter()
            .filter(|row| row["controlId"] == "GridList")
            .nth(1).unwrap();
        let cape_list = section["components"].as_array().unwrap().iter()
            .find(|comp| comp["type"] == "itemListComp").unwrap();
        assert_eq!(cape_list["totalItems"], 32);
        assert_eq!(cape_list["items"].as_array().unwrap().len(), 32);
    }

    #[test]
    fn only_explicit_allowlist_can_project_official_purchased() {
        let mut root = fixture();
        let item = json!({"id":"cape","creatorName":"Minecraft",
            "pieceType":"persona_capes","ownership":"NotOwned"});
        let ids = HashSet::from(["cape".to_owned()]);
        let stats = inject(&mut root, &[item], &[], &ids, "id").unwrap();
        assert_eq!(stats.ownership_projected, 1);
        let rows = root
            .pointer("/result/layout/0/rows")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            rows[2]["components"][1]["items"][0]["ownership"],
            "Purchased"
        );
    }
    #[test]
    fn unknown_page_keeps_original_in_caller() {
        let mut root =
            json!({"result":{"layout":[{"rows":[{"controlId":"Other","components":[]}]}]}});
        let snapshot = root.clone();
        let result = inject(&mut root, &[json!({"id":"x"})], &[], &HashSet::new(), "id");
        assert!(result.is_err());
        // Failed data is on a working copy, never shipped upstream.
        assert_eq!(root, snapshot);
    }
}
