//! Pure `daemon.json` editing, validation, managed-key merging, and system-disk
//! restoration helpers for the managed WSL2 Docker Engine.

use serde_json::{Map, Value};

use crate::settings::ENGINE_NETWORK_KEYS;

/// `daemon.json` keys the app writes from its settings: hidden from the
/// settings editor and refused there.
const MANAGED_DAEMON_KEYS: [&str; 6] = [
    "proxies",
    ENGINE_NETWORK_KEYS[0],
    ENGINE_NETWORK_KEYS[1],
    ENGINE_NETWORK_KEYS[2],
    ENGINE_NETWORK_KEYS[3],
    ENGINE_NETWORK_KEYS[4],
];

/// `daemon.json` as shown in the settings editor: pretty-printed, without
/// the managed keys. A missing file reads as `{}`.
pub(super) fn editable_daemon_config(current: &str) -> Result<String, String> {
    let mut document = if current.trim().is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(current) {
            Ok(Value::Object(object)) => object,
            Ok(_) => return Err(t!("runtime_host.error.daemon_json_not_object").into_owned()),
            Err(error) => {
                return Err(
                    t!("runtime_host.error.daemon_json_invalid", error = error).into_owned()
                );
            }
        }
    };
    for key in MANAGED_DAEMON_KEYS {
        document.remove(key);
    }
    serde_json::to_string_pretty(&Value::Object(document)).map_err(|error| error.to_string())
}

/// Checks the settings editor's `daemon.json` text before it is applied
/// (`dockerd --validate` still runs on the engine side).
pub fn validate_daemon_config(text: &str) -> Result<(), String> {
    parse_editable_daemon_config(text).map(|_| ())
}

/// Parses the editor's text. Keys the app sets itself are refused, since
/// they would conflict at dockerd start.
pub(super) fn parse_editable_daemon_config(text: &str) -> Result<Map<String, Value>, String> {
    let document = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(object)) => object,
        Ok(_) => return Err(t!("runtime_host.error.daemon_json_must_be_object").into_owned()),
        Err(error) => {
            return Err(t!(
                "runtime_host.error.daemon_json_not_valid_json",
                error = error
            )
            .into_owned());
        }
    };
    if document.contains_key("proxies") {
        return Err(t!("runtime_host.error.proxies_in_daemon_json").into_owned());
    }
    if let Some(key) = ENGINE_NETWORK_KEYS
        .iter()
        .find(|key| document.contains_key(**key))
    {
        return Err(t!("runtime_host.error.network_key_in_daemon_json", key = key).into_owned());
    }
    if document.contains_key("hosts") {
        return Err(t!("runtime_host.error.hosts_in_daemon_json").into_owned());
    }
    Ok(document)
}

/// Returns the new `daemon.json` text when a managed key must change.
/// Managed keys missing from `desired` are removed (an empty object counts
/// as missing). Refuses to touch a file that is not a JSON object, rather
/// than overwriting a user's broken config.
pub(super) fn merge_managed_keys(
    current: &str,
    desired: &Map<String, Value>,
) -> Result<Option<String>, String> {
    let mut document = if current.trim().is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(current) {
            Ok(Value::Object(object)) => object,
            Ok(_) => {
                return Err(t!("runtime_host.error.daemon_json_not_object_unchanged").into_owned());
            }
            Err(error) => {
                return Err(t!(
                    "runtime_host.error.daemon_json_invalid_unchanged",
                    error = error
                )
                .into_owned());
            }
        }
    };
    let effective = |value: Option<&Value>| {
        value
            .filter(|value| !matches!(value, Value::Object(object) if object.is_empty()))
            .cloned()
    };
    let mut changed = false;
    for key in MANAGED_DAEMON_KEYS {
        let wanted = effective(desired.get(key));
        if effective(document.get(key)) == wanted {
            continue;
        }
        changed = true;
        match wanted {
            Some(value) => {
                document.insert(key.into(), value);
            }
            None => {
                document.remove(key);
            }
        }
    }
    if !changed {
        return Ok(None);
    }
    let text = serde_json::to_string_pretty(&Value::Object(document))
        .map_err(|error| error.to_string())?;
    Ok(Some(format!("{text}\n")))
}

/// `daemon.json` to restore after replacing the system disk: the saved
/// file, plus any runtime from the new image's file (the NVIDIA runtime)
/// that the saved one lacks.
pub(super) fn restored_daemon_config(saved: &str, image: &str) -> Result<String, String> {
    let Value::Object(mut saved) =
        serde_json::from_str::<Value>(saved).map_err(|error| error.to_string())?
    else {
        return Err(t!("runtime_host.error.daemon_json_must_be_object").into_owned());
    };
    if let Ok(Value::Object(image)) = serde_json::from_str::<Value>(image) {
        if let Some(Value::Object(image_runtimes)) = image.get("runtimes") {
            let runtimes = saved
                .entry("runtimes")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(runtimes) = runtimes {
                for (name, runtime) in image_runtimes {
                    runtimes
                        .entry(name.clone())
                        .or_insert_with(|| runtime.clone());
                }
            }
        }
    }
    serde_json::to_string_pretty(&Value::Object(saved))
        .map(|text| format!("{text}\n"))
        .map_err(|error| error.to_string())
}
