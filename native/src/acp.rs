//! Literal ACP export only. Never resolve commands, environment values or agents.
use crate::{
    MAX_CACHE,
    application::pretty,
    catalog,
    files::{self, Guard, Snapshot},
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

pub struct Prepared {
    path: PathBuf,
    config: Snapshot,
    agents: Value,
    body: Vec<u8>,
}
fn named(value: &str) -> bool {
    value.as_bytes().first().is_some_and(u8::is_ascii_lowercase) && catalog::safe_id(value, 64)
}
fn literal(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| !s.contains(['\r', '\n', '\0']))
}

// Match core.config before validating ACP. Noncanonical URL/Python JSON forms
// keep the source adapter's exact parser rather than gaining new interpretations.
fn settings(value: &Value) -> Result<bool> {
    if value
        .get("version")
        .is_some_and(|v| v == true || v.is_f64() && v.as_f64() == Some(1.0))
    {
        return Ok(false);
    }
    ensure!(
        value.is_object() && value["version"].as_u64() == Some(1),
        Guard("run-init-or-provide-version1-config")
    );
    let list = json!([]);
    let map = json!({});
    let tools = value.get("tools").unwrap_or(&list);
    ensure!(
        tools.as_array().is_some_and(|v| v.len() <= 32),
        Guard("invalid-tool-selection")
    );
    let external = value
        .get("externally_managed_tools")
        .unwrap_or(&list)
        .as_array()
        .ok_or(Guard("invalid-external-tool-selection"))?;
    let mut ids = HashSet::new();
    ensure!(
        external.len() <= 32
            && external.iter().all(|v| v
                .as_str()
                .is_some_and(|name| named(name) && !name.contains('_') && ids.insert(name))),
        Guard("invalid-external-tool-selection")
    );
    let sources = value
        .get("catalog_sources")
        .unwrap_or(&list)
        .as_array()
        .filter(|v| v.len() <= 16)
        .ok_or(Guard("invalid-catalog-sources"))?;
    ensure!(
        sources.iter().all(|v| v.as_object().is_some_and(|m| m
            .keys()
            .all(|k| matches!(k.as_str(), "id" | "url" | "bearer_env" | "provider_id")))),
        Guard("catalog-url-and-environment-references-only")
    );
    ensure!(
        sources.iter().all(|v| v
            .get("provider_id")
            .is_none_or(|id| id.as_str().is_some_and(|id| catalog::safe_id(id, 128)))),
        Guard("exact-catalog-provider-id-required")
    );
    ensure!(
        value.get("mcp_servers").unwrap_or(&map).is_object()
            && value.get("acp_agents").unwrap_or(&map).is_object(),
        Guard("object-integration-config-required")
    );
    let providers = value
        .get("model_providers")
        .unwrap_or(&map)
        .as_object()
        .filter(|v| v.len() <= 32)
        .ok_or(Guard("bounded-model-providers-required"))?;
    let source_ids = sources
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect::<HashSet<_>>();
    for (name, provider) in providers {
        // Python's set membership can reject unhashable JSON values itself.
        if provider
            .get("source")
            .is_some_and(|v| v.is_array() || v.is_object())
        {
            return Ok(false);
        }
        ensure!(
            named(name)
                && provider
                    .as_object()
                    .is_some_and(|p| p.keys().all(|k| matches!(
                        k.as_str(),
                        "source" | "base_url" | "credential_env" | "protocol"
                    )))
                && provider["source"]
                    .as_str()
                    .is_some_and(|s| source_ids.contains(s)),
            Guard("explicit-catalog-provider-reference-required")
        );
        let url = provider["base_url"]
            .as_str()
            .filter(|s| s.chars().count() <= 4096 && !s.contains(['\r', '\n', '\0']))
            .ok_or(Guard("safe-provider-url-required"))?;
        if !url.is_ascii()
            || url
                .bytes()
                .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
            || url.contains('\\')
            || !url.starts_with("https://")
            || url[8..]
                .split(['/', '?', '#'])
                .next()
                .is_none_or(str::is_empty)
        {
            return Ok(false);
        }
        let Ok(parsed) = reqwest::Url::parse(url) else {
            return Ok(false);
        };
        let query = parsed.query_pairs().collect::<Vec<_>>();
        if query.iter().any(|(key, _)| !key.is_ascii()) {
            return Ok(false);
        }
        ensure!(
            parsed.host_str().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none_or(str::is_empty)
                && parsed.fragment().is_none_or(str::is_empty)
                && !query.iter().any(|(key, val)| !val.is_empty()
                    && [
                        "key",
                        "token",
                        "password",
                        "secret",
                        "credential",
                        "authorization"
                    ]
                    .iter()
                    .any(|word| key.to_ascii_lowercase().contains(word))),
            Guard("provider-https-without-embedded-credentials-required")
        );
        ensure!(
            provider["credential_env"]
                .as_str()
                .is_some_and(catalog::environment_name),
            Guard("credential-environment-name-required")
        );
        ensure!(
            matches!(
                provider["protocol"].as_str(),
                Some(
                    "openai-completions"
                        | "openai-responses"
                        | "anthropic-messages"
                        | "google-generative-ai"
                )
            ),
            Guard("explicit-supported-provider-protocol-required")
        );
    }
    ensure!(
        value
            .get("client_versions")
            .unwrap_or(&map)
            .as_object()
            .is_some_and(|versions| versions.len() <= 64
                && versions.iter().all(|(name, version)| named(name)
                    && version.as_str().is_some_and(|s| !s.is_empty()
                        && s.len() <= 128
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric()
                                || matches!(c, b'.' | b'+' | b'_' | b'-'))))),
        Guard("native-client-version-map-required")
    );
    let integrations = value
        .get("integrations")
        .unwrap_or(&map)
        .as_object()
        .filter(|v| v.len() <= 64)
        .ok_or(Guard("bounded-client-integration-map-required"))?;
    ensure!(
        integrations.iter().all(|(name, surfaces)| named(name)
            && surfaces.as_object().is_some_and(|m| m
                .iter()
                .all(
                    |(key, v)| matches!(key.as_str(), "mcp" | "models" | "acp") && v.is_boolean()
                ))),
        Guard("explicit-client-integration-surfaces-required")
    );
    if value.get("cache_budget_bytes").is_none() {
        return Ok(false);
    }
    ensure!(
        value["cache_budget_bytes"]
            .as_u64()
            .is_some_and(|n| (64 * 1024 * 1024..=8 * 1024 * 1024 * 1024).contains(&n)),
        Guard("invalid-cache-budget")
    );
    Ok(true)
}

pub fn prepare(path: &Path, state: &Path) -> Result<Option<Prepared>> {
    let config =
        files::snapshot(path, MAX_CACHE)?.ok_or(Guard("run-init-or-provide-version1-config"))?;
    let Ok(value) = serde_json::from_slice::<Value>(&config.bytes) else {
        return Ok(None);
    };
    if !settings(&value)? {
        return Ok(None);
    }
    let agents = value
        .get("acp_agents")
        .cloned()
        .unwrap_or_else(|| json!({}));
    for (name, agent) in agents
        .as_object()
        .ok_or(Guard("object-acp-agents-required"))?
    {
        ensure!(
            named(name)
                && agent.as_object().is_some_and(|v| v
                    .keys()
                    .all(|k| matches!(k.as_str(), "command" | "args" | "env_names"))),
            Guard("safe-acp-agent-required")
        );
        ensure!(
            literal(&agent["command"]) && agent["command"].as_str().is_some_and(|s| !s.is_empty()),
            Guard("literal-acp-command-required")
        );
        ensure!(
            agent
                .get("args")
                .is_none_or(|v| v.as_array().is_some_and(|v| v.iter().all(literal))),
            Guard("literal-acp-arguments-required")
        );
        ensure!(
            agent
                .get("env_names")
                .is_none_or(|v| v.as_array().is_some_and(|v| v
                    .iter()
                    .all(|v| v.as_str().is_some_and(catalog::environment_name)))),
            Guard("acp-environment-names-required")
        );
    }
    let body = pretty(&json!({"version":1,"agents":agents}))?;
    if body.len() > MAX_CACHE
        || std::fs::symlink_metadata(state.join("acp-agents.json"))
            .is_ok_and(|info| info.len() > MAX_CACHE as u64)
    {
        return Ok(None);
    }
    Ok(Some(Prepared {
        path: path.to_owned(),
        config,
        agents,
        body,
    }))
}

pub fn export(prepared: Prepared, state: &Path) -> Result<Value> {
    let _writer = files::lock(&state.join("writer.lock"), false)?;
    ensure!(
        files::snapshot(&prepared.path, MAX_CACHE)?.as_ref() == Some(&prepared.config),
        Guard("concurrent-file-change")
    );
    let target = state.join("acp-agents.json");
    let prior = files::snapshot(&target, MAX_CACHE)?;
    // Python's read_text uses universal newlines and preserves the existing
    // permissions when unchanged. Do not relabel a no-op as a chmod/update.
    let same_text = prior
        .as_ref()
        .map(|s| std::str::from_utf8(&s.bytes))
        .transpose()?
        .is_some_and(|s| s.replace("\r\n", "\n").replace('\r', "\n").as_bytes() == prepared.body);
    let changed = if same_text {
        ensure!(
            files::snapshot(&target, MAX_CACHE)? == prior,
            Guard("concurrent-file-change")
        );
        false
    } else {
        files::replace(&target, &prepared.body, 0o600, prior.as_ref(), MAX_CACHE)?
    };
    Ok(
        json!({"agents":prepared.agents.as_object().unwrap().len(),"changed":changed,
        "status":"exported","transport":"stdio","agentsStarted":0}),
    )
}
