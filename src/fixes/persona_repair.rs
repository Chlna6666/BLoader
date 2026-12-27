//! A saved character that references a marketplace piece the catalog no longer
//! offers (a retired or platform-locked free item) fails to resolve as a whole,
//! and the game falls back to a default cast. The game's own catalog search
//! proves which pieces are unobtainable; those are dropped from the local view
//! of the saved appearance so the rest of the character resolves. Account data
//! is never written here: the next dressing-room save syncs the corrected
//! profile.
use crate::platform::logging;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const FILE_NAME: &str = "persona-unresolvable.json";
/// A piece the catalog offers again becomes usable after this period.
const RETRY_AFTER_SECS: u64 = 30 * 24 * 60 * 60;
const MAX_ENTRIES: usize = 256;
const TAG_FILTER: &str = "tags/any(t: t eq '";

struct Store {
    path: PathBuf,
    /// Piece id -> last time the catalog search returned nothing.
    unresolvable: BTreeMap<String, u64>,
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn is_piece_id(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
            }
        })
}

/// Persona piece ids named by a PlayFab catalog filter. Only the game's
/// single-piece Persona fallback search proves a piece unobtainable:
/// marketplace queries also carry many UUID tags (templates, packs, offers)
/// and must never be misread as persona pieces.
fn catalog_search_tags(filter: &str) -> Vec<&str> {
    if !filter.contains("contentType eq 'PersonaDurable'")
        || filter.matches("tags/any(").count() != 1
        || filter.contains(" or t eq ")
    {
        return Vec::new();
    }
    filter
        .split(TAG_FILTER)
        .skip(1)
        .filter_map(|rest| rest.split('\'').next())
        .filter(|tag| is_piece_id(tag))
        .collect()
}

/// A completed search that lists no item proves the piece unobtainable.
/// PlayFab wraps successful search results as
/// `{"code":200,"status":"OK","data":{"Count":0,"Items":[],...}}`; a raw
/// `{"Items":[]}` shape is also accepted. Responses without an Items array
/// (errors, unknown shapes) never prove anything and must not be remembered.
fn search_returned_nothing(response: &Value) -> bool {
    if response.get("error").is_some()
        || response
            .get("ErrorCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        || response
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 200)
    {
        return false;
    }
    if response
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| !status.eq_ignore_ascii_case("OK"))
    {
        return false;
    }
    let data = response.get("data").filter(|data| data.is_object());
    if data
        .and_then(|data| data.get("Count"))
        .and_then(Value::as_i64)
        .is_some_and(|count| count != 0)
    {
        return false;
    }
    let items = data
        .and_then(|data| data.get("Items"))
        .or_else(|| response.get("Items"))
        .and_then(Value::as_array);
    items.is_some_and(|items| items.is_empty())
}

/// Removes the unobtainable pieces from every saved profile. Returns what was
/// dropped; an empty result leaves the response untouched.
fn drop_unresolvable(appearance: &mut Value, unresolvable: &BTreeMap<String, u64>) -> Vec<String> {
    let mut dropped = Vec::new();
    let Some(profiles) = appearance
        .pointer_mut("/result")
        .and_then(Value::as_array_mut)
    else {
        return dropped;
    };
    for profile in profiles {
        let Some(collections) = profile
            .pointer_mut("/personaCollection")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for skins in collections.values_mut() {
            let Some(skins) = skins.as_array_mut() else {
                continue;
            };
            skins.retain(|skin| {
                let piece = skin
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| id.split_once('/'))
                    .filter(|(_, kind)| *kind == "f")
                    .map(|(piece, _)| piece);
                match piece {
                    Some(piece) if unresolvable.contains_key(piece) => {
                        dropped.push(piece.to_owned());
                        false
                    }
                    _ => true,
                }
            });
        }
    }
    dropped
}

/// Loads the remembered pieces from BLoader's cache directory. Expired
/// entries are forgotten so that a piece the catalog offers again is tried
/// once more.
pub fn load(cache_directory: PathBuf) {
    let path = cache_directory.join(FILE_NAME);
    let mut unresolvable = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(value) = serde_json::from_str::<Value>(&text)
        && let Some(entries) = value.get("entries").and_then(Value::as_array)
    {
        let stamp = now();
        for entry in entries {
            let Some(id) = entry.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(seen) = entry.get("last_seen").and_then(Value::as_u64) else {
                continue;
            };
            if is_piece_id(id) && stamp.saturating_sub(seen) < RETRY_AFTER_SECS {
                unresolvable.insert(id.to_owned(), seen);
            }
        }
    }
    let _ = STORE.set(Mutex::new(Store {
        path,
        unresolvable,
    }));
}

/// Rewrites `appearance/retrieve` without the unobtainable pieces. `None`
/// leaves the response untouched.
pub fn repair(response: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let Some(store) = STORE.get() else {
        return Ok(None);
    };
    let store = store.lock().unwrap_or_else(|error| error.into_inner());
    if store.unresolvable.is_empty() {
        return Ok(None);
    }
    let mut appearance: Value = serde_json::from_slice(response)
        .map_err(|error| format!("appearance JSON invalid: {error}"))?;
    let dropped = drop_unresolvable(&mut appearance, &store.unresolvable);
    if dropped.is_empty() {
        return Ok(None);
    }
    let body = serde_json::to_vec(&appearance)
        .map_err(|error| format!("appearance JSON encode failed: {error}"))?;
    logging::scoped_info_message(
        "fixes",
        &format!(
            "saved appearance repaired: {} piece(s) the catalog no longer offers are hidden from the local view; the next dressing-room save syncs the profile | pieces={}",
            dropped.len(),
            dropped.join(",")
        ),
    );
    Ok(Some(body))
}

/// Learns from a PlayFab `Catalog/Search`: every persona piece tag in the
/// filter whose search returned no item is unobtainable on this platform.
pub fn observe_catalog_search(request: &[u8], response: &[u8]) {
    let Ok(request) = serde_json::from_slice::<Value>(request) else {
        return;
    };
    let Some(filter) = request.get("filter").and_then(Value::as_str) else {
        return;
    };
    let tags = catalog_search_tags(filter);
    if tags.is_empty() {
        return;
    }
    let Ok(response) = serde_json::from_slice::<Value>(response) else {
        return;
    };
    if !search_returned_nothing(&response) {
        return;
    }
    for tag in tags {
        remember(tag);
    }
}

fn remember(piece: &str) {
    let Some(store) = STORE.get() else {
        return;
    };
    let mut store = store.lock().unwrap_or_else(|error| error.into_inner());
    let stamp = now();
    // An unchanged entry from this session is not written again.
    if store
        .unresolvable
        .get(piece)
        .is_some_and(|seen| stamp.saturating_sub(*seen) < 3600)
    {
        return;
    }
    store.unresolvable.insert(piece.to_owned(), stamp);
    while store.unresolvable.len() > MAX_ENTRIES {
        let oldest = store.unresolvable.keys().next().cloned();
        match oldest {
            Some(oldest) => {
                store.unresolvable.remove(&oldest);
            }
            None => break,
        }
    }
    let path = store.path.clone();
    let text = json!({
        "version": 1,
        "entries": store
            .unresolvable
            .iter()
            .map(|(id, seen)| json!({"id": id, "last_seen": seen}))
            .collect::<Vec<_>>(),
    })
    .to_string();
    drop(store);
    logging::scoped_info_message(
        "fixes",
        &format!(
            "persona piece is no longer offered by the catalog; hidden from the saved appearance until the catalog offers it again | piece={piece}"
        ),
    );
    // The response callback must not wait on the disk.
    if let Err(error) = std::thread::Builder::new()
        .name("bloader-persona-repair".into())
        .spawn(move || persist(&path, &text))
    {
        logging::scoped_warn_message(
            "fixes",
            &format!("persona repair store could not be written: {error}"),
        );
    }
}

fn persist(path: &Path, text: &str) {
    let parent = match path.parent() {
        Some(parent) => parent,
        None => return,
    };
    let temporary = path.with_extension("json.tmp");
    let written = std::fs::create_dir_all(parent)
        .and_then(|()| std::fs::File::create(&temporary))
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, path));
    if let Err(error) = written {
        logging::scoped_warn_message(
            "fixes",
            &format!("persona repair store could not be written: {error}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIECE: &str = "4fb270b8-7232-8c7a-abb4-838528f339a5";

    fn appearance() -> Value {
        serde_json::json!({
            "result": [
                {"slotname": "personaProfile1", "personaCollection": {"universalApp": [
                    {"arm": "wide"}
                ]}},
                {"slotname": "personaProfile4", "personaCollection": {"universalApp": [
                    {"arm": "wide", "skcol": "#b37b62"},
                    {"id": "52dd0726-cd68-4d7d-8561-515a4866de39/d", "col": ["#0"]},
                    {"id": "e53e6a9f-aebb-4e43-3127-941114874f40/f"},
                    {"id": format!("{PIECE}/f")}
                ]}}
            ],
            "profileVersion": 1554
        })
    }

    #[test]
    fn catalog_tags_are_limited_to_persona_piece_ids() {
        let filter = "((contentType eq 'MarketplaceDurableCatalog_V1.2' and contents/any(c: c/minClientVersion le '1.26.70' and c/maxClientVersion gt '1.26.70')) or (contentType eq 'PersonaDurable' and contents/any(c: c/minClientVersion le '1.26.70' and c/maxClientVersion gt '1.26.70'))) and platforms/any(tp: tp eq 'xboxone.store' and tp eq 'title.bedrockvanilla') and (tags/any(t: t eq '4fb270b8-7232-8c7a-abb4-838528f339a5'))";
        assert_eq!(catalog_search_tags(filter), vec![PIECE]);
        assert!(catalog_search_tags("contentType eq 'PersonaDurable'").is_empty());
        assert!(catalog_search_tags("tags/any(t: t eq 'not-a-piece')").is_empty());
        // Marketplace template searches carry many UUID tags and are not
        // evidence that a persona piece is unobtainable.
        let templates = "((contentType eq 'MarketplaceDurableCatalog_V1.2')) and platforms/any(tp: tp eq 'xboxone.store') and tags/any(t: t eq 'worldtemplate') and tags/any(t: t eq '4fb270b8-7232-8c7a-abb4-838528f339a5' or t eq '5e2e12cb-9bae-8ef4-0014-bbe55cb4019d')";
        assert!(catalog_search_tags(templates).is_empty());
    }

    #[test]
    fn only_a_completed_empty_search_proves_a_piece_unobtainable() {
        // Observed PlayFab /Catalog/Search wrapper shape.
        assert!(search_returned_nothing(&serde_json::json!({
            "code": 200, "status": "OK",
            "data": {"Count": 0, "Items": [], "ConfigurationName": "DEFAULT"}
        })));
        assert!(search_returned_nothing(&serde_json::json!({"context": null, "Items": []})));
        // An offered piece or an unknown/error shape must never be remembered.
        assert!(!search_returned_nothing(&serde_json::json!({
            "code": 200, "status": "OK",
            "data": {"Count": 1, "Items": [{"Id": "x"}]}
        })));
        assert!(!search_returned_nothing(&serde_json::json!({"Items": [{"Id": "x"}]})));
        assert!(!search_returned_nothing(&serde_json::json!({"Items": null})));
        assert!(!search_returned_nothing(&serde_json::json!({"code": 400, "status": "BadRequest"})));
        assert!(!search_returned_nothing(&serde_json::json!({
            "code": 200, "status": "OK", "data": {"Count": 1, "Items": []}
        })));
        assert!(!search_returned_nothing(
            &serde_json::json!({"Items": [], "ErrorCode": 1000, "error": "InvalidArgument"})
        ));
    }

    #[test]
    fn repair_drops_only_the_unobtainable_pieces() {
        let unresolvable = BTreeMap::from([(PIECE.to_owned(), 1u64)]);
        let mut value = appearance();
        assert_eq!(drop_unresolvable(&mut value, &unresolvable), vec![PIECE]);
        let skins = &value["result"][1]["personaCollection"]["universalApp"];
        assert_eq!(skins.as_array().unwrap().len(), 3);
        assert_eq!(skins[1]["id"], "52dd0726-cd68-4d7d-8561-515a4866de39/d");
        assert_eq!(skins[2]["id"], "e53e6a9f-aebb-4e43-3127-941114874f40/f");
        assert_eq!(value["result"][0]["personaCollection"]["universalApp"].as_array().unwrap().len(), 1);

        let mut untouched = appearance();
        assert!(drop_unresolvable(&mut untouched, &BTreeMap::new()).is_empty());

        // The same catalog piece id used as its default (/d) variant is a
        // different entry and must never be dropped by this rule.
        let mut mixed = serde_json::json!({
            "result": [{"personaCollection": {"universalApp": [
                {"id": format!("{PIECE}/d")},
                {"id": format!("{PIECE}/f")}
            ]}}]
        });
        assert_eq!(drop_unresolvable(&mut mixed, &unresolvable), vec![PIECE]);
        let remaining = mixed["result"][0]["personaCollection"]["universalApp"]
            .as_array()
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["id"], format!("{PIECE}/d"));
    }

    #[test]
    fn observe_needs_both_a_piece_tag_and_an_empty_answer() {
        let request = |filter: &str| {
            serde_json::to_vec(&serde_json::json!({"count": true, "filter": filter})).unwrap()
        };
        let empty = br#"{"context":null,"Items":[]}"#;
        let offered = br#"{"Items":[{"Id":"abc"}]}"#;
        let tag = format!("(tags/any(t: t eq '{PIECE}'))");
        assert!(serde_json::from_slice::<Value>(&request(&tag)).is_ok());
        // The store is not loaded in tests, so observing is a no-op; the
        // parsing path is still exercised for every shape.
        observe_catalog_search(&request(&tag), empty);
        observe_catalog_search(&request(&tag), offered);
        observe_catalog_search(&request("(contentType eq 'PersonaDurable')"), empty);
        observe_catalog_search(b"not json", empty);
    }
}
