use anyhow::Context;
use anyhow::Result;
use clap::Args;
use codex_api::ApiError;
use codex_api::ModelsClient;
use codex_api::ReqwestTransport;
use codex_api::TransportError;
use codex_config::ConfigLoadOptions;
use codex_core::config::bootstrap_auth_config;
use codex_core::config::find_codex_home;
use codex_core::config::load_config_toml_with_layer_stack;
use codex_core::config::resolve_bootstrap_http_client_factory;
use codex_http_client::ClientRouteClass;
use codex_login::default_client::ClientRedirectPolicy;
use codex_login::default_client::create_client_for_route_async;
use codex_model_provider::BearerAuthProvider;
use codex_models_manager::bundled_models_response;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::config_types::ForcedLoginMethod;
use codex_protocol::config_types::ShellEnvironmentPolicyFilter;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::ProfileV2Name;
use codex_utils_path::write_atomically;
use codex_utils_redacted_string::RedactedString;
use serde_json::Value;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

mod api_key;

use api_key::KeyEntryReason;
use api_key::read_api_key;
use api_key::save_api_key;
use codex_cli::COMPAT_BASE_INSTRUCTIONS;

const CLAUDE_DEFAULT_MODEL: &str = "claude-opus-5-5";
const ANTHROPIC_VERSION: &str = "2026-10-21";

#[cfg(test)]
#[path = "provider_mode_tests.rs"]
mod tests;

#[derive(Args, Debug, Default)]
pub(super) struct ProviderMode {
    /// Use GitHub Copilot (the default Qudiks provider).
    #[arg(long, global = true, conflicts_with_all = ["codex", "openai_api", "claude_api", "endpoint"])]
    pub github: bool,

    /// Use Codex with your ChatGPT subscription; sign in on first launch.
    #[arg(long, global = true, conflicts_with_all = ["openai_api", "claude_api", "endpoint"])]
    pub codex: bool,

    /// Use the OpenAI API; a single word immediately after this flag sets the API key.
    #[arg(long, global = true, conflicts_with_all = ["claude_api", "endpoint"])]
    pub openai_api: bool,

    /// Use the Claude API; a single word immediately after this flag sets the API key.
    #[arg(long, global = true, conflicts_with = "endpoint")]
    pub claude_api: bool,

    #[arg(skip)]
    pub api_key: Option<RedactedString>,

    /// Use an OpenAI-compatible Chat Completions server, e.g. localhost:8080.
    #[arg(long, global = true, value_name = "URL")]
    pub endpoint: Option<String>,
}
impl ProviderMode {
    pub fn selected(&self) -> bool {
        self.github || self.codex || self.openai_api || self.claude_api || self.endpoint.is_some()
    }

    pub async fn prepare(
        &self,
        overrides: &mut CliConfigOverrides,
        profile: Option<&ProfileV2Name>,
        cwd: Option<&Path>,
    ) -> Result<()> {
        if self.github {
            overrides
                .raw_overrides
                .push("model_provider=github-copilot".into());
            return Ok(());
        }
        if self.codex {
            let home = find_codex_home()?;
            let cwd = AbsolutePathBuf::relative_to_current_dir(cwd.unwrap_or(Path::new(".")))?;
            let cli_overrides = overrides.parse_overrides().map_err(anyhow::Error::msg)?;
            let explicit_model = cli_overrides.iter().any(|(path, _)| path == "model");
            let loaded = load_config_toml_with_layer_stack(
                &home,
                Some(&cwd),
                cli_overrides,
                ConfigLoadOptions {
                    loader_overrides: crate::loader_overrides_for_profile_at_codex_home(
                        profile, &home,
                    ),
                    ..Default::default()
                },
            )
            .await?;
            anyhow::ensure!(
                loaded
                    .config_layer_stack
                    .required_model_provider()
                    .is_none_or(|id| id == "openai"),
                "The selected provider conflicts with the managed model provider requirement"
            );
            anyhow::ensure!(
                codex_login::auth::read_codex_api_key_from_env().is_none(),
                "--codex uses ChatGPT sign-in. Unset CODEX_API_KEY for this launch, or use --openai-api."
            );
            let mut auth_config = bootstrap_auth_config(&home, &loaded)?;
            anyhow::ensure!(
                auth_config.managed_auth_policy.allows_login_method(
                    ForcedLoginMethod::Chatgpt,
                    /*forced_login_method*/ None,
                    auth_config.forced_chatgpt_workspace_id.as_deref(),
                ),
                "ChatGPT sign-in is disabled by managed authentication policy"
            );
            // Inspect the saved login before upstream's forced-login check can remove it.
            auth_config.forced_login_method = None;
            auth_config.managed_auth_policy.allowed_login_methods = None;
            if let Some(auth) = auth_config
                .load_auth(/*enable_codex_api_key_env*/ false)
                .await?
            {
                anyhow::ensure!(
                    auth.uses_codex_backend(),
                    "--codex needs ChatGPT sign-in. Run `qudiks login` first; your saved API login was left unchanged."
                );
            }
            overrides.raw_overrides.extend([
                "model_provider=openai".into(),
                "forced_login_method=chatgpt".into(),
                "model_catalog_json=false".into(),
            ]);
            if !explicit_model
                && loaded.config_toml.model_provider.as_deref() != Some("openai")
                && loaded.config_toml.model.is_some()
            {
                overrides.raw_overrides.push("model=\"\"".into());
            }
            return Ok(());
        }
        let api_key_provider = if self.openai_api {
            Some(api_key::OPENAI)
        } else if self.claude_api {
            Some(api_key::CLAUDE)
        } else {
            None
        };
        let (id, name) = api_key_provider.map_or(("endpoint", "Custom endpoint"), |provider| {
            (provider.id, provider.name)
        });
        overrides.raw_overrides.push(format!(
            "model_providers.{id}.name={}",
            toml::Value::String(name.into())
        ));
        let home = find_codex_home()?;
        let cwd = AbsolutePathBuf::relative_to_current_dir(cwd.unwrap_or(Path::new(".")))?;
        let loader_overrides = crate::loader_overrides_for_profile_at_codex_home(profile, &home);
        let loaded = load_config_toml_with_layer_stack(
            &home,
            Some(&cwd),
            overrides.parse_overrides().map_err(anyhow::Error::msg)?,
            ConfigLoadOptions {
                loader_overrides,
                ..Default::default()
            },
        )
        .await?;
        let http_client_factory = resolve_bootstrap_http_client_factory(
            &loaded.config_toml,
            loaded
                .config_layer_stack
                .requirements()
                .feature_requirements
                .as_ref(),
        )?;
        let required_provider = loaded.config_layer_stack.required_model_provider();
        anyhow::ensure!(
            required_provider.is_none_or(|required| required == id),
            "The selected provider conflicts with the managed model provider requirement"
        );
        let mut config = loaded.config_toml;
        let provider = config.model_providers.entry(id.into()).or_default();
        anyhow::ensure!(
            provider.auth.is_none() && provider.aws.is_none() && provider.gateway_oauth.is_none(),
            "Provider mode requires a bearer key, not command-backed, AWS, or gateway authentication"
        );
        provider.name = name.into();
        provider.base_url = Some(match &self.endpoint {
            Some(endpoint) => normalize_endpoint(endpoint)?,
            None if self.claude_api => "https://api.anthropic.com/v1".into(),
            None => "https://api.openai.com/v1".into(),
        });
        provider.wire_api = serde_json::from_value(Value::String(
            if self.openai_api {
                "responses"
            } else if self.claude_api {
                "anthropic_messages"
            } else {
                "chat_completions"
            }
            .into(),
        ))?;
        provider.requires_openai_auth = false;
        provider.supports_websockets = false;
        provider.supports_standalone_web_search = false;
        provider.model_catalog_url = None;
        provider.include_internal_metadata = false;

        let key_env = provider.env_key.clone();
        let mut save_key = self.api_key.is_some();
        let mut key = if let Some(key) = &self.api_key {
            provider.env_key = None;
            Some(key.trim().to_owned())
        } else {
            provider
                .api_key()?
                .or_else(|| {
                    provider
                        .experimental_bearer_token
                        .as_ref()
                        .map(|token| token.to_string())
                })
                .filter(|key| !key.trim().is_empty())
        };
        if let Some(api_key_provider) = api_key_provider
            && key.is_none()
        {
            key = if self.openai_api {
                codex_login::read_openai_api_key_from_env()
            } else {
                std::env::var(api_key_provider.env_var)
                    .ok()
                    .filter(|key| !key.trim().is_empty())
            };
            if key.is_some() {
                provider.env_key = Some(api_key_provider.env_var.into());
            } else {
                key = Some(
                    tokio::task::spawn_blocking(move || {
                        read_api_key(api_key_provider, KeyEntryReason::Missing)
                    })
                    .await??,
                );
                save_key = true;
                provider.env_key = None;
            }
        }
        let mut api = provider.to_api_provider(/*auth_mode*/ None)?;
        let mut request_url = api.url_for_path("models");
        if self.claude_api {
            api.headers.insert(
                "anthropic-version",
                http::HeaderValue::from_static(ANTHROPIC_VERSION),
            );
            let mut url = url::Url::parse(&request_url)?;
            url.query_pairs_mut().append_pair("limit", "512");
            request_url = url.into();
        }
        let client = create_client_for_route_async(
            http_client_factory,
            request_url.clone(),
            ClientRouteClass::Api,
            ClientRedirectPolicy::Reject,
        )
        .await?;
        let (body, _) = loop {
            let models = ModelsClient::new(
                ReqwestTransport::from_http_client(client.clone()),
                api.clone(),
                Arc::new(BearerAuthProvider {
                    token: key.clone(),
                    ..Default::default()
                }),
            );
            let result = tokio::time::timeout(
                Duration::from_secs(/*secs*/ 15),
                models.list_models_raw(
                    request_url.clone(),
                    http::HeaderMap::new(),
                    Some(/*response_body_limit_bytes*/ 1_048_576),
                ),
            )
            .await
            .context("model discovery timed out")?;
            match (result, api_key_provider) {
                (Ok(response), _) => break response,
                (
                    Err(
                        ApiError::Transport(TransportError::Http {
                            status: http::StatusCode::UNAUTHORIZED,
                            ..
                        })
                        | ApiError::Api {
                            status: http::StatusCode::UNAUTHORIZED,
                            ..
                        },
                    ),
                    Some(api_key_provider),
                ) => {
                    key = Some(
                        tokio::task::spawn_blocking(move || {
                            read_api_key(api_key_provider, KeyEntryReason::Rejected)
                        })
                        .await??,
                    );
                    save_key = true;
                    provider.env_key = None;
                }
                (Err(error), _) => return Err(error.into()),
            }
        };
        let response: Value = serde_json::from_slice(&body).context("invalid /models response")?;
        let available = response["data"]
            .as_array()
            .context("/models must return a data array")?;
        if save_key && let (Some(api_key_provider), Some(key)) = (api_key_provider, &key) {
            let path = match profile {
                Some(profile) => home.join(format!("{profile}.config.toml")),
                None => home.join("config.toml"),
            };
            save_api_key(&path, api_key_provider, key).await?;
        }
        let bundled = bundled_models_response()?;
        let mut catalog = Vec::new();
        for (index, entry) in available.iter().take(512).enumerate() {
            let Some(slug) = entry["id"].as_str().filter(|slug| slug.len() <= 256) else {
                continue;
            };
            let known = bundled.models.iter().find(|model| model.slug == slug);
            if self.openai_api && known.is_none() {
                continue;
            }
            let mut model = known.cloned().unwrap_or_else(|| model_info_from_slug(slug));
            if self.openai_api && model.visibility != ModelVisibility::List {
                continue;
            }
            model.visibility = ModelVisibility::List;
            model.supported_in_api = true;
            model.use_responses_lite = false;
            model.supports_reasoning_effort_updates = false;
            if !self.openai_api {
                model.default_reasoning_level = None;
                model.supported_reasoning_levels.clear();
                model.supports_reasoning_summary_parameter = false;
                model.apply_patch_tool_type = Some(ApplyPatchToolType::Function);
                if known.is_none() {
                    let context = entry["meta"]["n_ctx_train"].as_i64().unwrap_or(32_768);
                    model.context_window = Some(context.clamp(4096, 1_048_576));
                    model.max_context_window = model.context_window;
                }
            }
            if self.claude_api {
                model.display_name = entry["display_name"].as_str().unwrap_or(slug).into();
                model.supported_reasoning_levels = [
                    (
                        ReasoningEffort::Low,
                        "Faster responses with less deliberation",
                    ),
                    (
                        ReasoningEffort::Medium,
                        "Moderate reasoning for everyday work",
                    ),
                    (
                        ReasoningEffort::High,
                        "More thorough reasoning for complex work",
                    ),
                    (
                        ReasoningEffort::XHigh,
                        "Deeper reasoning for difficult work",
                    ),
                    (ReasoningEffort::Max, "Maximum reasoning effort"),
                ]
                .into_iter()
                .filter(|(effort, _)| {
                    entry["capabilities"]["effort"][effort.as_str()]["supported"] == true
                })
                .map(|(effort, description)| ReasoningEffortPreset {
                    effort,
                    description: description.into(),
                })
                .collect();
                let default_effort = if matches!(slug, CLAUDE_DEFAULT_MODEL | "claude-haiku-5-5") {
                    ReasoningEffort::Medium
                } else {
                    ReasoningEffort::High
                };
                model.default_reasoning_level = model
                    .supported_reasoning_levels
                    .iter()
                    .find(|preset| preset.effort == default_effort)
                    .map(|preset| preset.effort.clone());
                model.priority = if slug == CLAUDE_DEFAULT_MODEL {
                    0
                } else {
                    i32::try_from(index)? + 1
                };
                model.context_window = entry["max_input_tokens"]
                    .as_i64()
                    .filter(|tokens| *tokens > 0)
                    .or(model.context_window);
                model.max_context_window = model.context_window;
                if entry["capabilities"]["image_input"]["supported"] == false {
                    model
                        .input_modalities
                        .retain(|modality| *modality != InputModality::Image);
                }
                model.include_skills_usage_instructions = true;
                model.include_apps_usage_instructions = true;
                model.include_plugin_usage_instructions = true;
                model
                    .model_messages
                    .get_or_insert_default()
                    .instructions_template = Some(COMPAT_BASE_INSTRUCTIONS.into());
            } else if let Some(messages) = &mut model.model_messages
                && let Some(instructions) = &mut messages.instructions_template
            {
                *instructions = instructions
                    .replace("You are Codex,", "You are Qudiks,")
                    .into();
            }
            catalog.push(model);
        }
        catalog.sort_by_key(|model| model.priority);
        let default = catalog
            .first()
            .context("no supported models found at the endpoint")?;
        let model = config
            .model
            .as_ref()
            .filter(|slug| catalog.iter().any(|model| &model.slug == *slug))
            .unwrap_or(&default.slug)
            .clone();
        let cache_dir = home.join("provider-models");
        std::fs::create_dir_all(&cache_dir)?;
        let mut endpoint_hash = DefaultHasher::new();
        provider.base_url.hash(&mut endpoint_hash);
        let catalog_path = cache_dir.join(format!("{id}-{:016x}.json", endpoint_hash.finish()));
        let catalog = ModelsResponse { models: catalog };
        write_atomically(&catalog_path, &serde_json::to_string(&catalog)?)?;
        let mut provider_override = toml::Value::try_from(&*provider)?;
        // The key is already in config or the environment; don't copy it into launch overrides.
        if let Some(table) = provider_override.as_table_mut() {
            for key in ["experimental_bearer_token", "http_headers", "query_params"] {
                table.remove(key);
            }
        }
        // Shell snapshots otherwise persist inherited API credentials alongside the session.
        let mut filters = config.shell_environment_policy.filters.unwrap_or_default();
        for pattern in config.shell_environment_policy.exclude.unwrap_or_default() {
            filters.insert(pattern, ShellEnvironmentPolicyFilter::Exclude);
        }
        for pattern in config
            .shell_environment_policy
            .include_only
            .unwrap_or_default()
        {
            filters.insert(pattern, ShellEnvironmentPolicyFilter::Include);
        }
        for name in [
            Some("OPENAI_API_KEY"),
            Some("ANTHROPIC_API_KEY"),
            key_env.as_deref(),
            provider.env_key.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            filters.retain(|pattern, _| !pattern.eq_ignore_ascii_case(name));
            filters.insert(name.into(), ShellEnvironmentPolicyFilter::Exclude);
        }
        overrides.raw_overrides.push(format!(
            "shell_environment_policy.filters={}",
            toml::Value::try_from(filters)?
        ));
        for (path, value) in [
            (format!("model_providers.{id}"), provider_override),
            ("model_provider".into(), toml::Value::String(id.into())),
            ("model".into(), toml::Value::String(model)),
            (
                "model_catalog_json".into(),
                toml::Value::String(catalog_path.to_string_lossy().into_owned()),
            ),
        ] {
            overrides.raw_overrides.push(format!("{path}={value}"));
        }
        if self.claude_api {
            overrides.raw_overrides.push(format!(
                "model_providers.{id}.http_headers.anthropic-version=\"{ANTHROPIC_VERSION}\""
            ));
        }
        if self.openai_api {
            // OpenAI rejects orgs on the API credit promo when requests look like Codex.
            overrides.raw_overrides.extend([
                format!("model_providers.{id}.http_headers.originator=\"qudiks\""),
                format!(
                    "model_providers.{id}.http_headers.user-agent=\"qudiks/{}\"",
                    env!("CARGO_PKG_VERSION")
                ),
            ]);
        }
        if !self.openai_api {
            overrides.raw_overrides.extend([
                "web_search=disabled".into(),
                "features.image_generation=false".into(),
            ]);
        }
        Ok(())
    }
}

fn normalize_endpoint(endpoint: &str) -> Result<String> {
    let endpoint = if endpoint.contains("://") {
        endpoint.to_string()
    } else {
        format!("http://{endpoint}")
    };
    let mut url = url::Url::parse(&endpoint).context("invalid endpoint URL")?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "endpoint must be an HTTP(S) base URL without credentials, query, or fragment"
    );
    if url.path().trim_matches('/').is_empty() {
        url.set_path("/v1");
    }
    Ok(url.to_string().trim_end_matches('/').into())
}
