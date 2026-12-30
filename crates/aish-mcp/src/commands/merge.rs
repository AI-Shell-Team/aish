use aish_config::{McpConfig, McpServerConfig};

/// Fold a typed [`McpConfig`] into a raw `config.yaml` document, in place.
///
/// The shell owns the file I/O (it hands the document to
/// `aish_config::ConfigLoader::update_raw`), so this function only edits the
/// `serde_yaml` tree — and it edits the `mcp` section *surgically* instead of
/// replacing it:
///
/// - the top-level `mcp` keys this editor owns (`enabled`, `request_timeout_ms`)
///   are set from `config`;
/// - `mcp.servers` is merged entry by entry, joined on `name`: our known fields
///   are written into the entry that already has that name — which keeps its
///   key order and every unknown key inside it (a hand-added `startup_grace_ms`,
///   a note, ...) — entries whose name is no longer configured are dropped
///   (that is what `remove` means), and servers that were not in the document
///   are appended in configuration order;
/// - every other key under `mcp:` and everything outside `mcp:` is left
///   untouched, key order included. That covers user extensions such as
///   `my_notes` and the fields of [`McpConfig`] this editor never changes
///   (`max_output_bytes`), so a hand-edited value cannot be clobbered by an
///   unrelated `/mcp` command.
///
/// A `null` document, or a `null` `mcp:` value, is normalized to an empty
/// mapping. A document whose root (or whose `mcp`) is not a mapping is rejected
/// rather than clobbered: a hand-broken config file must never be silently
/// replaced by a partial one.
///
/// The merge is deliberately derived from the *typed* config alone: fields the
/// shell changed in memory win, everything else comes from the file. It does
/// not read or write anything, so the caller stays responsible for the
/// (unlocked) read-modify-write window described on
/// `aish_config::ConfigLoader::update_raw`.
pub fn merge_into_document(
    document: &mut serde_yaml::Value,
    config: &McpConfig,
) -> Result<(), String> {
    if document.is_null() {
        *document = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }

    let mcp_key = serde_yaml::Value::String("mcp".to_string());
    let servers_key = serde_yaml::Value::String("servers".to_string());

    let root = document
        .as_mapping_mut()
        .ok_or_else(|| "the config document is not a mapping".to_string())?;
    if !root.contains_key(&mcp_key) {
        root.insert(
            mcp_key.clone(),
            serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        );
    }
    let mcp_value = root.get_mut(&mcp_key).expect("`mcp` was just inserted");
    if mcp_value.is_null() {
        *mcp_value = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }
    let mcp = mcp_value
        .as_mapping_mut()
        .ok_or_else(|| "`mcp` in the config document is not a mapping".to_string())?;

    // Only the `mcp` keys this editor owns are written: `enabled` and
    // `request_timeout_ms` here, `servers` merged below. Any other key under
    // `mcp:` — a user extension, or a field this shell never changes such as
    // `max_output_bytes` — keeps whatever the file has. `Mapping::insert` keeps
    // the slot of a key that is already present, so the file's own key order
    // survives the update.
    mcp.insert(
        serde_yaml::Value::String("enabled".to_string()),
        serde_yaml::Value::Bool(config.enabled),
    );
    mcp.insert(
        serde_yaml::Value::String("request_timeout_ms".to_string()),
        serde_yaml::Value::Number(config.request_timeout_ms.into()),
    );

    let mut typed_servers: Vec<(String, serde_yaml::Value)> =
        Vec::with_capacity(config.servers.len());
    for server in &config.servers {
        typed_servers.push((server.name.clone(), server_to_value(server)?));
    }

    // The configured list, not the file, decides which servers exist and in
    // which order; each configured server is joined with its existing entry so
    // its unknown keys survive.
    let existing = mcp
        .get(&servers_key)
        .and_then(serde_yaml::Value::as_sequence)
        .cloned()
        .unwrap_or_default();
    let mut merged: Vec<serde_yaml::Value> = Vec::with_capacity(typed_servers.len());
    let mut written = vec![false; typed_servers.len()];
    for entry in &existing {
        // A server entry is joined on `name`; an entry without one can only
        // belong to the (unusable) empty-name server, and is joined to it.
        let name = entry
            .get("name")
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or_default();
        let Some(index) = typed_servers.iter().position(|(typed, _)| typed == name) else {
            // No longer configured: drop the entry, unknown keys included.
            continue;
        };
        if written[index] {
            // The file lists the same name twice; keep its first entry only.
            continue;
        }
        written[index] = true;
        merged.push(merge_server_entry(entry, &typed_servers[index].1));
    }
    for (index, (_, value)) in typed_servers.iter().enumerate() {
        if !written[index] {
            merged.push(value.clone());
        }
    }
    mcp.insert(servers_key, serde_yaml::Value::Sequence(merged));

    Ok(())
}

/// Encode one typed server as the mapping written into `mcp.servers`.
fn server_to_value(server: &McpServerConfig) -> Result<serde_yaml::Value, String> {
    serde_yaml::to_value(server)
        .map_err(|error| format!("failed to encode the mcp server `{}`: {error}", server.name))
}

/// Overlay the typed fields of one server onto its existing YAML entry.
///
/// The existing mapping is kept — and therefore its key order — and only the
/// keys the typed model owns are replaced (appended when the entry did not have
/// them yet). Keys the typed model does not know (`startup_grace_ms`, notes,
/// ...) stay untouched and in place. An entry that is not a mapping cannot carry
/// unknown keys worth keeping and is replaced by the typed one.
fn merge_server_entry(
    existing: &serde_yaml::Value,
    typed: &serde_yaml::Value,
) -> serde_yaml::Value {
    let Some(mut merged) = existing.as_mapping().cloned() else {
        // Not a mapping: there are no unknown keys to keep, so the typed entry
        // replaces it.
        return typed.clone();
    };
    let Some(typed) = typed.as_mapping() else {
        return serde_yaml::Value::Mapping(merged);
    };
    for (key, value) in typed {
        merged.insert(key.clone(), value.clone());
    }
    serde_yaml::Value::Mapping(merged)
}
