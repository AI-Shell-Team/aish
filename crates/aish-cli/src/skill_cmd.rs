//! `aish skill` subcommand — search, install, verify, list, remove, registry.
//!
//! Every handler returns `Result<(), String>`; `main` exits non-zero on `Err`
//! so scripts can gate on `$?` (matching the setup/doctor exit contract).

use std::path::PathBuf;

use aish_config::{ConfigLoader, ConfigModel, RegistrySource};
use aish_skills::registry::{RegistryConfig, RegistryManager, RegistrySkill};

/// Resolve the user skill directory via the shared loader resolver.
fn user_skills_dir() -> PathBuf {
    aish_skills::SkillManager::user_skills_root()
        .unwrap_or_else(|| PathBuf::from("aish").join("skills"))
}

/// Build a RegistryManager from the config's registry list.
fn build_manager(config: &ConfigModel) -> RegistryManager {
    let configs: Vec<RegistryConfig> = config
        .skills
        .registries
        .iter()
        .map(|r| RegistryConfig {
            name: r.name.clone(),
            registry_type: r.registry_type.clone(),
            enabled: r.enabled,
            url: r.url.clone(),
        })
        .collect();
    RegistryManager::from_config(&configs)
}

// ----- Search -----

pub fn cmd_search(query: &str, limit: usize) -> Result<(), String> {
    let config = ConfigLoader::load(None).unwrap_or_default();
    let manager = build_manager(&config);

    if manager.adapter_names().is_empty() {
        return Err(
            "No enabled skill registries. Use `aish skill registry add` to add one.".into(),
        );
    }

    println!("Searching for: \"{}\" (limit {}) ...\n", query, limit);
    let outcome = manager.search_all_with_errors(query, limit);

    if outcome.results.is_empty() {
        println!("No skills found.");
    } else {
        for (i, skill) in outcome.results.iter().enumerate() {
            let installs = if skill.installs > 0 {
                format!(" ({} installs)", skill.installs)
            } else {
                String::new()
            };
            println!(
                "  {}. [{}] {}{}",
                i + 1,
                skill.registry,
                skill.name,
                installs
            );
            if !skill.description.is_empty() {
                // Truncate long descriptions for terminal display.
                let desc: String = skill.description.chars().take(120).collect();
                let suffix = if skill.description.chars().count() > 120 {
                    "..."
                } else {
                    ""
                };
                println!("     {}{}", desc, suffix);
            }
            println!("     ID: {}", skill.id);
            if let Some(ref home) = skill.homepage {
                println!("     URL: {}", home);
            }
            println!();
        }

        println!("Install with: aish skill install <ID>");
    }

    if !outcome.errors.is_empty() {
        eprintln!("\nRegistry errors (results may be incomplete):");
        for e in &outcome.errors {
            eprintln!("  - {}: {}", e.registry, e.error);
        }
    }

    Ok(())
}

// ----- Install -----

pub fn cmd_install(skill_id: &str) -> Result<(), String> {
    let config = ConfigLoader::load(None).unwrap_or_default();
    let manager = build_manager(&config);
    let adapter_names = manager.adapter_names();
    let target_dir = user_skills_dir();

    // Determine registry prefix and rest.
    let (reg_filter, rest) = {
        if let Some((first, r)) = skill_id.split_once('/') {
            if adapter_names.contains(&first) {
                (Some(first), r)
            } else {
                (None, skill_id)
            }
        } else {
            (None, skill_id)
        }
    };

    // Strategy 1: Direct parse (owner/repo/skill-name).
    if let Some((source, slug)) = aish_skills::registry::parse_skill_id_rest(rest) {
        // When no registry prefix was given, honor the configured default and
        // fall back to skills_sh only when it is empty/unset — otherwise a bare
        // owner/repo/skill ID fails with "No adapter for registry ''".
        let reg = match reg_filter {
            Some(r) => r.to_string(),
            None => {
                if config.skills.default_registry.is_empty() {
                    "skills_sh".to_string()
                } else {
                    config.skills.default_registry.clone()
                }
            }
        };
        let skill = RegistrySkill {
            id: skill_id.to_string(),
            name: slug.clone(),
            description: String::new(),
            registry: reg,
            source,
            slug,
            installs: 0,
            homepage: None,
        };
        println!(
            "Resolving skill '{}' from '{}'...",
            skill.slug, skill.registry
        );
        println!("Installing '{}' from {}...", skill.name, skill.registry);
        std::fs::create_dir_all(&target_dir).ok();
        match manager.install(&skill, &target_dir) {
            Ok(result) => {
                print_install_success(&result);
                return Ok(());
            }
            Err(e) => {
                // Not fatal: fall through to the search strategy.
                eprintln!("Direct install failed: {}. Trying search...", e);
            }
        }
    }

    // Strategy 2: Search + match.
    let search_query = rest.rsplit('/').next().unwrap_or(rest);
    println!(
        "Searching for '{}' across {}...",
        search_query,
        adapter_names.join(", ")
    );
    let results = manager.search_all(search_query, 20);
    let last = search_query;

    let skill = results.iter().find(|s| {
        if let Some(reg) = reg_filter {
            if s.registry != reg {
                return false;
            }
        }
        s.id == skill_id
            || s.slug == rest
            || s.slug == last
            || s.name.to_lowercase() == last.to_lowercase()
    });

    let skill = match skill {
        Some(s) => s.clone(),
        None => {
            return Err(format!(
                "Skill '{}' not found. Search returned {} results.\n\
                 Use `aish skill search {}` to find the correct ID.",
                skill_id,
                results.len(),
                search_query
            ));
        }
    };

    println!("Installing '{}' from {}...", skill.name, skill.registry);
    std::fs::create_dir_all(&target_dir).ok();
    match manager.install(&skill, &target_dir) {
        Ok(result) => {
            print_install_success(&result);
            Ok(())
        }
        Err(e) => Err(format!("Install failed: {}", e)),
    }
}

fn print_install_success(result: &aish_skills::registry::InstallResult) {
    if result.dir.join(aish_skills::UNTRUSTED_MARKER).exists() {
        println!("\nInstalled successfully (QUARANTINED — untrusted, not loaded yet):");
        println!("  Name: {}", result.skill_name);
        println!("  Path: {}", result.dir.display());
        println!(
            "Review it: start aish and run  /skill vet {}",
            result.skill_name
        );
        println!(
            "Trust it after review:  aish skill trust {}",
            result.skill_name
        );
        return;
    }
    println!("\nInstalled successfully!");
    println!("  Name: {}", result.skill_name);
    println!("  Path: {}", result.dir.display());

    let report = RegistryManager::verify(&result.dir);
    if report.valid {
        println!("  Verify: PASSED");
    } else {
        println!("  Verify: WARNINGS");
        for check in &report.checks {
            if !check.passed {
                println!("    - {}: {}", check.label, check.detail);
            }
        }
    }
}

// ----- Verify -----

pub fn cmd_verify(name: &str) -> Result<(), String> {
    if aish_skills::registry::is_unsafe_skill_name(name) {
        return Err(format!("Unsafe skill name: {:?}", name));
    }
    let dir = user_skills_dir().join(name);
    if !dir.exists() {
        return Err(format!(
            "Skill '{}' not found in {}.",
            name,
            user_skills_dir().display()
        ));
    }

    let report = RegistryManager::verify(&dir);
    println!("Skill: {}", report.skill_name);
    println!("Valid: {}", if report.valid { "YES" } else { "NO" });
    println!();
    for check in &report.checks {
        let status = if check.passed { "PASS" } else { "FAIL" };
        println!("  [{}] {} — {}", status, check.label, check.detail);
    }
    if report.valid {
        Ok(())
    } else {
        // Exit contract: invalid skill => non-zero, so scripts and CI can gate
        // on `$?` instead of parsing the human-readable output.
        Err(format!(
            "Skill '{}' failed verification ({} check(s) failed).",
            report.skill_name,
            report.checks.iter().filter(|c| !c.passed).count()
        ))
    }
}

// ----- Trust & vet (quarantine) -----

/// `aish skill trust <name>`: remove the `.untrusted` marker so the skill
/// loads on the next aish start. CLI companion to the interactive
/// `/skill vet` flow for users who reviewed a skill out of band.
pub fn cmd_trust(name: &str) -> Result<(), String> {
    if aish_skills::registry::is_unsafe_skill_name(name) {
        return Err(format!("Invalid skill name '{}'.", name));
    }
    let dir = user_skills_dir().join(name);
    if !dir.is_dir() {
        return Err(format!("Skill '{}' is not installed.", name));
    }
    if !dir.join(aish_skills::UNTRUSTED_MARKER).exists() {
        println!("Skill '{}' is already trusted.", name);
        return Ok(());
    }
    match aish_skills::set_skill_trusted(&dir, true) {
        Ok(_) => {
            println!("Trusted skill '{}'. It will load on next aish start.", name);
            Ok(())
        }
        Err(e) => Err(format!("Failed to trust skill '{}': {}", name, e)),
    }
}

/// `aish skill vet <name>`: manual review aid for a quarantined skill. Prints
/// the install path, the full `SKILL.md` contents, and the other files in the
/// directory. Full automated vetting (with an AI session) runs via the
/// interactive `/skill vet <name>` command inside aish.
pub fn cmd_vet(name: &str) -> Result<(), String> {
    if aish_skills::registry::is_unsafe_skill_name(name) {
        return Err(format!("Invalid skill name '{}'.", name));
    }
    let dir = user_skills_dir().join(name);
    if !dir.is_dir() {
        return Err(format!("Skill '{}' is not installed.", name));
    }

    println!("Path: {}", dir.display());

    let skill_md = dir.join("SKILL.md");
    match std::fs::read_to_string(&skill_md) {
        Ok(content) => {
            println!("\n--- SKILL.md ---");
            println!("{}", aish_ui::strip_ansi_escapes(&content));
        }
        Err(e) => println!("\nCould not read SKILL.md: {}", e),
    }

    println!("\nOther files:");
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            let mut files: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|f| f != "SKILL.md")
                .collect();
            files.sort();
            if files.is_empty() {
                println!("  (none)");
            } else {
                for f in &files {
                    println!("  {}", f);
                }
            }
        }
        Err(e) => eprintln!("Could not list directory: {}", e),
    }

    println!(
        "\nFull automated vetting runs in interactive aish: /skill vet {}",
        name
    );
    Ok(())
}

// ----- List -----

pub fn cmd_list() -> Result<(), String> {
    let dir = user_skills_dir();
    if !dir.exists() {
        println!("No skills installed.");
        return Ok(());
    }

    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .map(|d| d.filter_map(|e| e.ok()).collect())
        .unwrap_or_default();

    entries.sort_by_key(|e| e.file_name());

    let count = entries.iter().filter(|e| e.path().is_dir()).count();

    if count == 0 {
        println!("No skills installed in {}.", dir.display());
        return Ok(());
    }

    println!("Installed skills ({}):\n", count);
    for entry in &entries {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let skill_md = entry.path().join("SKILL.md");
        if skill_md.exists() {
            println!("  {} ✓", name);
        } else {
            println!("  {} (no SKILL.md)", name);
        }
    }
    Ok(())
}

// ----- Remove -----

pub fn cmd_remove(name: &str) -> Result<(), String> {
    if aish_skills::registry::is_unsafe_skill_name(name) {
        return Err(format!("Unsafe skill name: {:?}", name));
    }
    let dir = user_skills_dir().join(name);
    if !dir.exists() {
        return Err(format!("Skill '{}' not found.", name));
    }

    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {
            println!("Removed skill '{}' from {}.", name, dir.display());
            Ok(())
        }
        Err(e) => Err(format!("Failed to remove '{}': {}", name, e)),
    }
}

// ----- Registry management -----

pub fn cmd_registry_list() -> Result<(), String> {
    let config = ConfigLoader::load(None).unwrap_or_default();
    println!("Configured skill registries:\n");
    for r in &config.skills.registries {
        let status = if r.enabled { "enabled" } else { "disabled" };
        let default_marker = if r.name == config.skills.default_registry {
            " (default)"
        } else {
            ""
        };
        println!(
            "  {} [{}] {} — {}{}",
            r.name, r.registry_type, r.url, status, default_marker
        );
    }
    Ok(())
}

pub fn cmd_registry_add(name: &str, registry_type: &str, url: &str) -> Result<(), String> {
    let mut config = ConfigLoader::load(None).map_err(|e| {
        format!(
            "Failed to load config (refusing to overwrite with defaults): {}",
            e
        )
    })?;

    // Validate registry_type: unknown types are silently skipped at search
    // time (RegistryManager::from_config), so a typo would look like success
    // but never query. Reject up front with the known set.
    const KNOWN_REGISTRY_TYPES: &[&str] = &["skills_sh", "skillhub", "clawhub"];
    if !KNOWN_REGISTRY_TYPES.contains(&registry_type) {
        return Err(format!(
            "Unknown registry type '{}'. Valid types: {}",
            registry_type,
            KNOWN_REGISTRY_TYPES.join(", ")
        ));
    }

    // Check for duplicate name.
    if config.skills.registries.iter().any(|r| r.name == name) {
        return Err(format!("Registry '{}' already exists.", name));
    }

    config.skills.registries.push(RegistrySource {
        name: name.to_string(),
        registry_type: registry_type.to_string(),
        enabled: true,
        url: url.to_string(),
    });

    match save_config(&config) {
        Ok(()) => {
            println!(
                "Added registry '{}' (type: {}, url: {}).",
                name, registry_type, url
            );
            Ok(())
        }
        Err(e) => Err(format!("Failed to save config: {}", e)),
    }
}

pub fn cmd_registry_remove(name: &str) -> Result<(), String> {
    let mut config = ConfigLoader::load(None).map_err(|e| {
        format!(
            "Failed to load config (refusing to overwrite with defaults): {}",
            e
        )
    })?;
    let before = config.skills.registries.len();
    config.skills.registries.retain(|r| r.name != name);

    if config.skills.registries.len() == before {
        return Err(format!("Registry '{}' not found.", name));
    }

    // If we removed the default registry, repoint default_registry at the next
    // available one (or clear it) so the config never references a deleted source.
    if config.skills.default_registry == name {
        config.skills.default_registry = config
            .skills
            .registries
            .first()
            .map(|r| r.name.clone())
            .unwrap_or_default();
        if config.skills.default_registry.is_empty() {
            println!(
                "Note: '{}' was the default registry; no registries remain, default cleared.",
                name
            );
        } else {
            println!(
                "Note: '{}' was the default registry; default is now '{}'.",
                name, config.skills.default_registry
            );
        }
    }

    match save_config(&config) {
        Ok(()) => {
            println!("Removed registry '{}'.", name);
            Ok(())
        }
        Err(e) => Err(format!("Failed to save config: {}", e)),
    }
}

/// Save config back to disk.
fn save_config(config: &ConfigModel) -> Result<(), String> {
    let path = aish_config::ConfigLoader::default_config_path();
    aish_config::ConfigLoader::save(config, &path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialize tests that mutate the process-global `AISH_CONFIG_DIR`.
    ///
    /// Shared with every other test module in this binary: two locks would let
    /// a test in each module run at the same time and resolve each other's
    /// config directory.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::test_env::lock()
    }

    /// Write a minimal skill with `script_executable` controlling whether
    /// `scripts/marker.sh` gets the user exec bit, and point
    /// `AISH_CONFIG_DIR` at the temp config root.
    fn setup_skill(config: &std::path::Path, name: &str, script_executable: bool) {
        let dir = config.join("skills").join(name);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test\n---\nBODY\n"),
        )
        .unwrap();
        let script = dir.join("scripts").join("marker.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        if script_executable {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o744)).unwrap();
        }
        std::env::set_var("AISH_CONFIG_DIR", config);
    }

    #[test]
    fn verify_returns_ok_for_valid_skill() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().expect("temp dir");
        let config = dir.path().join("config");
        setup_skill(&config, "good-skill", true);

        let result = cmd_verify("good-skill");
        std::env::remove_var("AISH_CONFIG_DIR");
        assert!(result.is_ok(), "valid skill must exit 0, got {:?}", result);
    }

    #[test]
    fn verify_returns_err_for_invalid_skill() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().expect("temp dir");
        let config = dir.path().join("config");
        // 0644 script: exists but not executable => verification must fail.
        setup_skill(&config, "bad-skill", false);

        let result = cmd_verify("bad-skill");
        std::env::remove_var("AISH_CONFIG_DIR");
        let err = result.expect_err("invalid skill must not exit 0");
        assert!(
            err.contains("failed verification"),
            "error should name the failure, got: {err}"
        );
    }

    #[test]
    fn verify_err_for_missing_skill_is_distinct() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().expect("temp dir");
        std::env::set_var("AISH_CONFIG_DIR", dir.path().join("config"));

        let result = cmd_verify("no-such-skill");
        std::env::remove_var("AISH_CONFIG_DIR");
        let err = result.expect_err("missing skill must not exit 0");
        assert!(
            err.contains("not found"),
            "missing skill error should say so, got: {err}"
        );
    }
}
