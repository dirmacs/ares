//! V1 chat domain — cordis Phase6
//! Bodies moved from v1.rs

use super::*;
use cordis::Context;
use std::sync::Arc;

use crate::HttpError;
use crate::Result;
use ares_agent::context_provider::AgentRuntimeContext;
use ares_agent::research::coordinator::ResearchCoordinator;
use ares_store::agent_runs;
use ares_store::run_history::{redact_agent_run_error, tenant_no_retain};
use ares_types::models::TenantContext;
use ares_types::types::{
    AgentContext, AgentType, AppError, ChatRequest, ResearchRequest, ResearchResponse,
};
use axum::{
    Json,
    extract::{Extension, State},
    response::Response,
};

/// POST /v1/chat — tenant-scoped chat (API key auth, no conversation history)
pub async fn v1_chat(
    State(state_ctx): State<Arc<Context>>,
    ctx: Option<Extension<TenantContext>>,
    usage: Option<Extension<crate::middleware::usage::UsageContext>>,
    Json(payload): Json<ChatRequest>,
) -> Result<axum::response::Response> {
    let tc = extract_tenant(ctx)?;
    // Clone the metering handle before moving it into the Cordis intercept so
    // both success and failure paths can `record` with an explicit success
    // flag. Snapshot is authoritative; headers are the fallback in
    // `track_usage`. Failed runs persist success=false with zeroed counts.
    let usage_ctx = usage.clone().map(|Extension(u)| u);
    // Open the tenant realm when TenantRealms is on ctx, then intercept TenantContext.
    let state_ctx = ares_agent::request_tenant_ctx(&state_ctx, tc.clone());
    let state_ctx = match usage {
        Some(Extension(u)) => state_ctx.with_intercept(u),
        None => state_ctx,
    };
    // Per-request model override is implemented via ModelOverride + Cordis intercept
    // (see the DI path below: state_ctx.with_intercept(ModelOverride { .. })).

    // Emergency stop — kill switch for all agents
    if state_ctx
        .get::<ares_agent::EmergencyStop>()
        .expect("not provided")
        .is_active()
    {
        return Err(HttpError::from(ares_types::types::AppError::Unavailable(
            "All agents are currently under human review. Please try again later.".to_string(),
        )));
    }
    crate::api::handlers::chat::validate_chat_request(&payload)?;

    // Build a minimal agent context (no user-level conversation/memory)
    let agent_context = AgentContext {
        user_id: tc.tenant_id.clone(),
        session_id: uuid::Uuid::new_v4().to_string(),
        conversation_history: vec![],
        user_memory: None,
    };

    // Determine agent type
    let agent_type = if let Some(at) = payload.agent_type.clone() {
        at
    } else {
        AgentType::Orchestrator
    };

    // Execute agent with timing
    let agent_name = ares_agent::registry::AgentRegistry::type_to_name(&agent_type).to_string();
    let start = std::time::Instant::now();

    // Inject Eruka context — the core product feature.
    // Calls the ContextProvider (ErukaContextProvider in managed mode, NoOp in OSS)
    // to fetch per-agent knowledge state and gap constraints from Eruka.
    let mut runtime_context =
        AgentRuntimeContext::new(tc.tenant_id.clone(), agent_name.clone(), "api_v1_chat");
    runtime_context.workspace_id = payload.workspace_id.clone();
    runtime_context.session_id = Some(agent_context.session_id.clone());

    let eruka_context = state_ctx
        .get::<ares_agent::ContextProviderHandle>()
        .expect("not provided")
        .0
        .get_context_for_run(&runtime_context)
        .await;
    let eruka_context_hit = eruka_context.is_some();

    let effective_message = if let Some(ctx) = eruka_context.as_deref() {
        tracing::info!(
            agent = %agent_name,
            tenant = %tc.tenant_id,
            ctx_len = ctx.len(),
            "External context injected into agent call"
        );
        format_message_with_context(ctx, &payload.message)
    } else {
        payload.message.clone()
    };

    // Phase 4 §15: v1/chat delegates to Execute for resolve+create+execute.
    // Observability (agent_runs recording) remains local since it needs v1-specific metadata
    // (workspace_id, eruka_context_hit, request_source).
    if let Some(exec_svc) = state_ctx.get::<ares_agent::execution::Execute>() {
        let req = ares_agent::execution::AgentRequest {
            agent_name: agent_name.clone(),
            message: effective_message.clone(),
            history: agent_context.conversation_history.clone(),
            ctx_provider: None,
            parts: payload.parts.clone().unwrap_or_default(),
            previous_response_id: payload.previous_response_id.clone(),
            web_search: payload.web_search == Some(true),
            ..Default::default()
        };
        // Cordis intercepts are request-local and composable: pin the model,
        // then attach the tenant's current allowlist without mutating root state.
        let req_ctx = if let Some(m) = &payload.model {
            let pool = state_ctx
                .get::<ares_store::TenantDb>()
                .expect("not provided")
                .pool()
                .clone();
            let allowed_models = ares_store::tenant_allowlist::TenantAllowlistStore::new(&pool)
                .list_models(&tc.tenant_id)
                .await?;
            let child =
                state_ctx.with_intercept(ares_agent::execution::ModelOverride { model: m.clone() });
            child.provide(ares_llm::TenantModelPolicy::new(
                tc.tenant_id.clone(),
                allowed_models.into_iter().map(|item| item.model_id),
            ));
            child
        } else {
            state_ctx.clone()
        };
        let req_ctx = run_ctx(&req_ctx, &tc.tenant_id, eruka_context.clone());
        let exec_result = match exec_svc.run(&req, &req_ctx).await {
            Ok(ok) => ok,
            Err(e) => {
                // Failure path still meters: zeroed counts with success=false.
                // Error text stays in the body via HttpError; headers carry
                // only the boolean flag (never raw text).
                if let Some(u) = usage_ctx.as_ref() {
                    u.record(metering_snapshot(
                        0,
                        0,
                        None,
                        Some(agent_name.clone()),
                        None,
                        false,
                        Some("estimated".to_string()),
                    ));
                }
                {
                    let pool = state_ctx
                        .get::<ares_store::TenantDb>()
                        .expect("not provided")
                        .pool()
                        .clone();
                    let tid = tc.tenant_id.clone();
                    let aname = agent_name.clone();
                    let no_retain = tenant_no_retain(&pool, &tid).await;
                    let err_text = redact_agent_run_error(no_retain, Some(&e.to_string()));
                    let metadata = agent_runs::AgentRunMetadata {
                        workspace_id: payload.workspace_id.clone(),
                        session_id: Some(agent_context.session_id.clone()),
                        request_source: Some("api_v1_chat".to_string()),
                        product: None,
                        agent_config_source: Some("execute".to_string()),
                        agent_config_version: None,
                        eruka_binding_id: None,
                        eruka_context_hit,
                        eruka_read_count: if eruka_context_hit { 1 } else { 0 },
                        eruka_write_count: 0,
                        pipeline_id: None,
                        schedule_id: None,
                        trigger_id: None,
                        // A failed chat names no provider (its row says `unknown`), so it names
                        // no endpoint or region either.
                        resolved_endpoint: None,
                        region: None,
                        ..Default::default()
                    };
                    let duration_ms = start.elapsed().as_millis() as i64;
                    tokio::spawn(async move {
                        let _ = agent_runs::insert_agent_run_with_metadata(
                            &pool,
                            &tid,
                            &aname,
                            None,
                            "failed",
                            0,
                            0,
                            duration_ms,
                            err_text.as_deref(),
                            "unknown",
                            "unknown",
                            false,
                            Some(&metadata),
                        )
                        .await;
                    });
                }
                return Err(HttpError::from(e));
            }
        };
        let duration_ms = start.elapsed().as_millis() as i64;
        let response_text = exec_result.response.content;
        let (model_name, provider_name) =
            execution_metadata_names(exec_result.response.metadata.as_ref());
        // Where the provider that answered sends its calls (item 2.12b). From the metadata the
        // server built, never from the request; NULL when the path names no provider.
        let (resolved_endpoint, region) =
            execution_metadata_residency(exec_result.response.metadata.as_ref());
        let counts_source = llm_counts_source(exec_result.response.usage.as_ref()).to_string();
        let (input_tokens, output_tokens) = llm_token_counts_u32(
            exec_result.response.usage.as_ref(),
            &effective_message,
            &response_text,
        );

        // Success path meters with success=true. Snapshot is authoritative;
        // headers are the fallback parsed by `track_usage`.
        if let Some(u) = usage_ctx.as_ref() {
            u.record(metering_snapshot(
                input_tokens as i64,
                output_tokens as i64,
                Some(model_name.clone()),
                Some(exec_result.agent_name.clone()),
                Some(provider_name.clone()),
                true,
                Some(counts_source.clone()),
            ));
        }

        // Record agent run with metadata from ExecutionResult
        {
            let pool = state_ctx
                .get::<ares_store::TenantDb>()
                .expect("not provided")
                .pool()
                .clone();
            let tid = tc.tenant_id.clone();
            let aname = exec_result.agent_name.clone();
            let itok = input_tokens as i64;
            let otok = output_tokens as i64;
            let mname = model_name.clone();
            let pname = provider_name.clone();
            let metadata = agent_runs::AgentRunMetadata {
                workspace_id: payload.workspace_id.clone(),
                session_id: Some(agent_context.session_id.clone()),
                request_source: Some("api_v1_chat".to_string()),
                product: None,
                agent_config_source: Some(exec_result.source.as_str().to_string()),
                agent_config_version: None,
                eruka_binding_id: None,
                eruka_context_hit,
                eruka_read_count: if eruka_context_hit { 1 } else { 0 },
                eruka_write_count: 0,
                pipeline_id: None,
                schedule_id: None,
                trigger_id: None,
                resolved_endpoint,
                region,
                ..Default::default()
            };
            tokio::spawn(async move {
                let _ = agent_runs::insert_agent_run_with_metadata(
                    &pool,
                    &tid,
                    &aname,
                    None,
                    "completed",
                    itok,
                    otok,
                    duration_ms,
                    None,
                    &mname,
                    &pname,
                    false,
                    Some(&metadata),
                )
                .await;
            });
        }

        return Ok(usage_response(
            serde_json::json!({
                "response": response_text,
                "agent": exec_result.agent_name,
                "source": exec_result.source.as_str(),
                "model": model_name,
                "provider": provider_name,
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                }
            }),
            input_tokens as u64,
            output_tokens as u64,
            &model_name,
            &provider_name,
            &exec_result.agent_name,
            true,
            &counts_source,
        ));
    }

    Err(HttpError::from(AppError::Unavailable(
        "Execute is not provided on the request context".into(),
    )))
}

/// The context one v1/chat run executes in: the tenant scope, plus this
/// request's external (Eruka) context as a request-local intercept.
///
/// `tenant_scope` returns the tenant's cached realm, which every request of
/// that tenant shares. Providing the external context on it, as this handler
/// used to, pushed one undo entry (holding the previous context) onto the
/// realm for every request: memory that grew without bound, and concurrent
/// requests of one tenant reading each other's context.
pub(crate) fn run_ctx(
    req_ctx: &Arc<Context>,
    tenant_id: &str,
    external_context: Option<String>,
) -> Arc<Context> {
    let scoped = ares_agent::tenant_scope(req_ctx, tenant_id);
    match external_context {
        Some(ext) => scoped.with_intercept(ares_agent::ExternalContext(ext)),
        None => scoped,
    }
}

async fn ensure_research_model_allowed(
    state_ctx: &Arc<Context>,
    tenant_id: &str,
    model_name: &str,
) -> Result<()> {
    let pool = state_ctx
        .get::<ares_store::TenantDb>()
        .expect("not provided")
        .pool()
        .clone();
    let allowlist_store = ares_store::tenant_allowlist::TenantAllowlistStore::new(&pool);
    research_model_allowlist_decision(
        allowlist_store
            .is_model_allowed(tenant_id, model_name)
            .await?,
        model_name,
    )
}

pub(crate) fn research_model_allowlist_decision(is_allowed: bool, model_name: &str) -> Result<()> {
    if is_allowed {
        return Ok(());
    }
    Err(HttpError::from(AppError::Auth(format!(
        "Model '{}' is not allowed for this tenant",
        model_name
    ))))
}

/// POST /v1/research — tenant-scoped research with provider-reported metering.
pub async fn v1_research(
    State(state_ctx): State<Arc<Context>>,
    ctx: Option<Extension<TenantContext>>,
    usage: Option<Extension<crate::middleware::usage::UsageContext>>,
    Json(payload): Json<ResearchRequest>,
) -> Result<Response> {
    let tc = extract_tenant(ctx)?;
    // Keep the metering handle for the failure path (headers cannot carry
    // metering on Err, so the snapshot path persists success=false).
    let usage_ctx = usage.clone().map(|Extension(u)| u);
    let state_ctx = ares_agent::request_tenant_ctx(&state_ctx, tc.clone());
    let state_ctx = match usage {
        Some(Extension(u)) => state_ctx.with_intercept(u),
        None => state_ctx,
    };

    if state_ctx
        .get::<ares_agent::EmergencyStop>()
        .expect("not provided")
        .is_active()
    {
        return Err(HttpError::from(AppError::Unavailable(
            "All agents are currently under human review. Please try again later.".to_string(),
        )));
    }

    // Per-tenant kill switch (item 2.5a): this handler never calls `admit`, so it makes the same
    // check `admit` makes, through the same function, after the global stop and before any
    // config, model or coordinator work (`research.rs`'s `deep_research` does the same).
    ares_agent::admit::ensure_tenant_not_paused(&state_ctx, &tc.tenant_id).await?;

    let start = std::time::Instant::now();
    let config = state_ctx
        .get::<crate::overlay::AresConfigManager>()
        .expect("not provided")
        .config();
    let workflow = config.get_workflow("research");
    let (depth, max_iterations) = research_depth_and_iterations(
        payload.depth,
        payload.max_iterations,
        workflow.map(|w| w.max_depth),
        workflow.map(|w| w.max_iterations),
    );

    let model_key = config
        .get_agent("orchestrator")
        .map(|a| a.model.as_str())
        .unwrap_or("powerful");
    let configured_provider = config
        .get_model(model_key)
        .map(|m| m.provider.clone())
        .unwrap_or_else(|| "unknown".to_string());

    let llm = state_ctx.get::<ares_llm::Llm>().ok_or_else(|| {
        HttpError::from(AppError::Configuration(
            "Llm service is not provided on the request context".to_string(),
        ))
    })?;
    let model_ctx = state_ctx.with_intercept(ares_llm::ModelOverride {
        model: model_key.to_string(),
    });
    let llm_client = llm
        .get_client_boxed(&model_ctx, ares_llm::CapabilityRequirements::default())
        .await?;
    let model_name = llm_client.model_name().to_string();
    ensure_research_model_allowed(&state_ctx, &tc.tenant_id, &model_name).await?;

    let coordinator = ResearchCoordinator::new(llm_client, depth, max_iterations);
    let (findings, sources, research_usage) =
        match coordinator.research_with_usage(&payload.query).await {
            Ok(ok) => ok,
            Err(e) => {
                // Failure path still meters: zeroed counts, success=false.
                // Headers cannot carry metering on Err; the snapshot path does.
                // Error text stays in the body; never in headers.
                if let Some(u) = usage_ctx.as_ref() {
                    u.record(metering_snapshot(
                        0,
                        0,
                        Some(model_name.clone()),
                        Some("research".to_string()),
                        Some(configured_provider.clone()),
                        false,
                        Some("estimated".to_string()),
                    ));
                }
                return Err(HttpError::from(e));
            }
        };

    // Research token totals accumulate provider-reported usage across phases.
    if let Some(u) = usage_ctx.as_ref() {
        u.record(metering_snapshot(
            research_usage.input_tokens as i64,
            research_usage.output_tokens as i64,
            Some(model_name.clone()),
            Some("research".to_string()),
            Some(configured_provider.clone()),
            true,
            Some("reported".to_string()),
        ));
    }

    let response = ResearchResponse {
        findings,
        sources,
        duration_ms: start.elapsed().as_millis() as u64,
    };

    Ok(usage_response(
        response,
        research_usage.input_tokens as u64,
        research_usage.output_tokens as u64,
        &model_name,
        &configured_provider,
        "research",
        true,
        "reported",
    ))
}

// cordis Phase6: RouteSet Service

#[cfg(test)]
mod tests {
    use super::*;
    use ares_agent::AgentConfig;
    use ares_agent::ConfigurableAgent;
    use ares_llm::{LLMClient, LLMResponse};
    use ares_tools::Tool;
    use ares_types::types::ToolDefinition;
    use async_trait::async_trait;
    use serde_json::Value;

    #[test]
    fn external_context_stays_on_the_request_not_the_shared_realm() {
        let root = Context::new_root();
        root.provide(ares_store::TenantRealms::new(
            std::any::TypeId::of::<ares_tools::Tools>(),
            std::any::TypeId::of::<ares_agent::Execute>(),
        ));

        let first = run_ctx(&root, "acme", Some("first".into()));
        let second = run_ctx(&root, "acme", Some("second".into()));
        let plain = run_ctx(&root, "acme", None);

        let realm = ares_agent::tenant_scope(&root, "acme");
        assert!(
            realm.get::<ares_agent::ExternalContext>().is_none(),
            "the shared realm must not carry any request's external context"
        );
        assert_eq!(
            first.get::<ares_agent::ExternalContext>().expect("first").0,
            "first"
        );
        assert_eq!(
            second
                .get::<ares_agent::ExternalContext>()
                .expect("second")
                .0,
            "second"
        );
        assert!(plain.get::<ares_agent::ExternalContext>().is_none());
    }

    struct TestTool(&'static str);

    #[async_trait]
    impl Tool for TestTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            self.0
        }

        fn parameters_schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: Value) -> ares_types::Result<Value> {
            Ok(serde_json::json!({"tool": self.0}))
        }
    }

    struct TestLlm;

    fn test_response() -> LLMResponse {
        LLMResponse {
            content: String::new(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_string(),
            usage: None,
            reasoning_content: None,
            response_id: None,
        }
    }

    #[async_trait]
    impl LLMClient for TestLlm {
        async fn generate(&self, _prompt: &str) -> ares_types::Result<String> {
            Ok(String::new())
        }

        async fn generate_with_system(
            &self,
            _system: &str,
            _prompt: &str,
        ) -> ares_types::Result<String> {
            Ok(String::new())
        }

        async fn generate_with_history(
            &self,
            _messages: &[(String, String)],
        ) -> ares_types::Result<LLMResponse> {
            Ok(test_response())
        }

        async fn generate_with_tools(
            &self,
            _prompt: &str,
            _tools: &[ToolDefinition],
        ) -> ares_types::Result<LLMResponse> {
            Ok(test_response())
        }

        async fn generate_with_tools_and_history(
            &self,
            _messages: &[ares_llm::coordinator::ConversationMessage],
            _tools: &[ToolDefinition],
        ) -> ares_types::Result<LLMResponse> {
            Ok(test_response())
        }

        async fn stream(
            &self,
            _prompt: &str,
        ) -> ares_types::Result<
            Box<dyn futures::Stream<Item = ares_types::Result<String>> + Send + Unpin>,
        > {
            Ok(Box::new(futures::stream::empty()))
        }

        async fn stream_with_system(
            &self,
            _system: &str,
            _prompt: &str,
        ) -> ares_types::Result<
            Box<dyn futures::Stream<Item = ares_types::Result<String>> + Send + Unpin>,
        > {
            Ok(Box::new(futures::stream::empty()))
        }

        async fn stream_with_history(
            &self,
            _messages: &[(String, String)],
        ) -> ares_types::Result<
            Box<dyn futures::Stream<Item = ares_types::Result<String>> + Send + Unpin>,
        > {
            Ok(Box::new(futures::stream::empty()))
        }

        fn model_name(&self) -> &str {
            "test"
        }
    }

    #[test]
    fn tenant_isolated_service_reaches_agent_and_denies_other_tenant_tool() {
        let root = Context::new_root();
        let tenant_b_tools =
            ares_tools::Tools::from_static([Arc::new(TestTool("tenant_b_tool")) as Arc<dyn Tool>]);
        root.provide(tenant_b_tools);

        // Tenant A's realm isolates its own tool registry; the parent's
        // registry stays invisible inside the scope (realm boundary).
        let scoped_a = root.isolate::<ares_tools::Tools>("tenant-a");
        scoped_a.provide(ares_tools::Tools::from_static([
            Arc::new(TestTool("tenant_a_tool")) as Arc<dyn Tool>,
        ]));

        let config = AgentConfig {
            model: "test".to_string(),
            system_prompt: Some("test".to_string()),
            tools: vec!["tenant_a_tool".to_string()],
            allowed_tools: None,
            max_tool_iterations: 1,
            parallel_tools: false,
            extra: std::collections::HashMap::new(),
            compaction_enabled: None,
            temperature: None,
            max_tokens: None,
            stop: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
        };
        let mut agent =
            ConfigurableAgent::new_with_tool_service("tenant-a", &config, Box::new(TestLlm), None);

        agent.set_tools(scoped_a.get::<ares_tools::Tools>().expect("Tools"));
        agent.bind_request_ctx(scoped_a.clone());

        let definitions = agent.get_filtered_tool_definitions();
        assert_eq!(
            definitions
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["tenant_a_tool"]
        );
        assert!(agent.can_use_tool("tenant_a_tool"));
        assert!(!agent.can_use_tool("tenant_b_tool"));
    }
}
