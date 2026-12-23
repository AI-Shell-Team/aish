use std::path::Path;

use aish_config::{ConfigLoader, ConfigModel};

use crate::protocol::{
    ConfigInfo, ConfigUpdateParams, McpListResult, McpServerInfo, MemoryDeleteResult,
    MemoryEntryInfo, MemoryListResult, RpcError, SkillInfo, SkillsListResult,
};

fn map_config_error(error: impl std::fmt::Display) -> RpcError {
    RpcError::internal(format!("config error: {error}"))
}

pub fn config_info(config_path: Option<&Path>) -> Result<ConfigInfo, RpcError> {
    let config = ConfigLoader::load(config_path).map_err(map_config_error)?;
    Ok(config_info_from(&config))
}

fn config_info_from(config: &ConfigModel) -> ConfigInfo {
    let memory = config.memory.clone().unwrap_or_default();
    ConfigInfo {
        model: config.model.clone(),
        api_base: config.api_base.clone(),
        api_key_set: !config.api_key.trim().is_empty(),
        api: config.api.as_str().to_string(),
        temperature: config.temperature,
        max_tokens: config.max_tokens,
        reasoning_effort: config.reasoning_effort.as_str().to_string(),
        context_token_budget: config.context_token_budget,
        auto_compact_enabled: config.context_auto_compact.enabled,
        memory_recall: memory.auto_recall,
        memory_retain: memory.auto_retain,
        session_db_path: config.session_db_path.clone(),
    }
}

pub fn update_config(
    config_path: Option<&Path>,
    params: ConfigUpdateParams,
) -> Result<ConfigInfo, RpcError> {
    if let Some(model) = &params.model {
        if model.trim().is_empty() {
            return Err(RpcError::invalid_params("model must not be empty"));
        }
    }
    let parsed_api = params
        .api
        .as_deref()
        .map(str::parse::<aish_core::ApiProtocol>)
        .transpose()
        .map_err(RpcError::invalid_params)?;
    if let Some(temperature) = params.temperature {
        if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
            return Err(RpcError::invalid_params(
                "temperature must be a finite value between 0 and 2",
            ));
        }
    }
    if let Some(max_tokens) = params.max_tokens {
        if max_tokens < ConfigLoader::MIN_MAX_TOKENS {
            return Err(RpcError::invalid_params(format!(
                "max_tokens must be at least {}; use max_tokens_clear to remove the cap",
                ConfigLoader::MIN_MAX_TOKENS
            )));
        }
    }
    if params.max_tokens.is_some() && params.max_tokens_clear {
        return Err(RpcError::invalid_params(
            "max_tokens and max_tokens_clear cannot both be set",
        ));
    }
    let path = config_path
        .map(Path::to_path_buf)
        .unwrap_or_else(ConfigLoader::default_config_path);
    ConfigLoader::update_raw(&path, |document| {
        let mapping = document.as_mapping_mut().ok_or_else(|| {
            aish_core::AishError::Config("config root must be a YAML mapping".to_string())
        })?;
        let mut insert = |key: &str, value: serde_yaml::Value| {
            mapping.insert(serde_yaml::Value::String(key.to_string()), value);
        };
        if let Some(model) = params.model.as_ref().map(|v| v.trim().to_string()) {
            insert("model", serde_yaml::Value::String(model));
        }
        if let Some(api_base) = params.api_base.as_ref().map(|v| v.trim().to_string()) {
            insert("api_base", serde_yaml::Value::String(api_base));
        }
        if let Some(api_key) = params.api_key.as_ref() {
            insert("api_key", serde_yaml::Value::String(api_key.clone()));
        }
        if let Some(api) = parsed_api {
            insert("api", serde_yaml::Value::String(api.as_str().to_string()));
        }
        if let Some(temperature) = params.temperature {
            insert(
                "temperature",
                serde_yaml::to_value(temperature)
                    .map_err(|error| aish_core::AishError::Config(error.to_string()))?,
            );
        }
        if let Some(max_tokens) = params.max_tokens {
            insert(
                "max_tokens",
                serde_yaml::Value::Number(serde_yaml::Number::from(max_tokens)),
            );
        } else if params.max_tokens_clear {
            mapping.remove("max_tokens");
        }
        Ok(())
    })
    .map_err(map_config_error)?;
    config_info(Some(&path))
}

pub fn list_skills() -> SkillsListResult {
    let mut manager = aish_skills::SkillManager::new();
    let _ = manager.load_all_skills();
    let skills = manager
        .list_skills()
        .into_iter()
        .map(|skill| SkillInfo {
            name: skill.metadata.name.clone(),
            description: skill.metadata.description.clone(),
            path: skill.file_path.clone(),
            quarantined: skill.quarantined,
            context: Some(match skill.metadata.context {
                aish_skills::SkillExecutionContext::Inline => "inline".to_string(),
                aish_skills::SkillExecutionContext::SubAgent => "subagent".to_string(),
            }),
            allowed_tools: skill.metadata.allowed_tools.clone().unwrap_or_default(),
        })
        .collect();
    SkillsListResult { skills }
}

pub fn list_mcp(config_path: Option<&Path>) -> Result<McpListResult, RpcError> {
    let config = ConfigLoader::load(config_path).map_err(map_config_error)?;
    let (settings, _warnings) = aish_mcp::resolve_settings(&config.mcp);
    let servers = settings
        .servers
        .into_iter()
        .map(|server| McpServerInfo {
            name: server.name.clone(),
            transport: server.transport.as_str().to_string(),
            enabled: server.enabled,
            trust: server.trust.as_str().to_string(),
        })
        .collect();
    Ok(McpListResult {
        enabled: config.mcp.enabled,
        servers,
    })
}

fn memory_category_name(category: &aish_core::MemoryCategory) -> &'static str {
    match category {
        aish_core::MemoryCategory::Preference => "preference",
        aish_core::MemoryCategory::Environment => "environment",
        aish_core::MemoryCategory::Solution => "solution",
        aish_core::MemoryCategory::Pattern => "pattern",
        aish_core::MemoryCategory::Other => "other",
    }
}

fn memory_scope_name(scope: &aish_core::MemoryScope) -> &'static str {
    match scope {
        aish_core::MemoryScope::User => "user",
        aish_core::MemoryScope::Host => "host",
        aish_core::MemoryScope::Project => "project",
    }
}

pub fn list_memory() -> Result<MemoryListResult, RpcError> {
    let manager = aish_memory::MemoryManager::new(aish_memory::MemoryManager::default_path())
        .map_err(|error| RpcError::internal(format!("memory error: {error}")))?;
    let entries = manager
        .list()
        .iter()
        .map(|entry| MemoryEntryInfo {
            id: entry.id,
            content: entry.content.clone(),
            category: memory_category_name(&entry.category).to_string(),
            scope: memory_scope_name(&entry.scope).to_string(),
            source: entry.source.clone(),
            importance: entry.importance,
            created_at: entry.created_at.clone(),
            expires_at: entry.expires_at.clone(),
        })
        .collect();
    Ok(MemoryListResult { entries })
}

pub fn delete_memory(id: i64) -> Result<MemoryDeleteResult, RpcError> {
    let mut manager = aish_memory::MemoryManager::new(aish_memory::MemoryManager::default_path())
        .map_err(|error| RpcError::internal(format!("memory error: {error}")))?;
    let removed = manager
        .remove(id)
        .map_err(|error| RpcError::internal(format!("memory error: {error}")))?;
    Ok(MemoryDeleteResult { removed })
}

pub fn policy_info() -> Result<serde_json::Value, RpcError> {
    let policy = aish_security::load_policy(None);
    serde_json::to_value(policy)
        .map_err(|error| RpcError::internal(format!("policy serialize error: {error}")))
}
