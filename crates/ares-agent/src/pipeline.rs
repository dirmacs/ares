//! Inter-agent pipeline execution engine.

use crate::execution::{AgentRequest, Execute};
use ares_store::PostgresClient;
use ares_store::agent_runs::{self, AgentRunMetadata};
use ares_store::schedules::{AgentPipeline, PipelineStore};
use cordis::{Context, Disposable, Service};
use serde_json::Value;
use std::sync::Arc;
use tokio::task::JoinHandle;

fn format_message_with_context(context: &str, message: &str) -> String {
    format!("{context}\n\n---\nUser message: {message}")
}

fn llm_token_counts_u64(
    usage: Option<&ares_llm::client::TokenUsage>,
    input_fallback: &str,
    output_fallback: &str,
) -> (u64, u64) {
    if let Some(u) = usage {
        (u.prompt_tokens as u64, u.completion_tokens as u64)
    } else {
        (
            crate::memory::estimate_tokens(input_fallback) as u64,
            crate::memory::estimate_tokens(output_fallback) as u64,
        )
    }
}

fn ctx_tracker(
    ctx: &std::sync::Arc<cordis::Context>,
) -> Option<std::sync::Arc<dyn crate::RunTracker>> {
    ctx.get::<crate::Execute>()?.run_tracker().cloned()
}

fn track_start(
    ctx: &std::sync::Arc<cordis::Context>,
    run_id: &str,
    tenant_id: &str,
    agent: &str,
    source: Option<&str>,
) {
    if let Some(t) = ctx_tracker(ctx) {
        t.start_run(run_id, tenant_id, agent, source);
    }
}

fn track_finish(ctx: &std::sync::Arc<cordis::Context>, run_id: &str, status: &str) {
    if let Some(t) = ctx_tracker(ctx) {
        t.finish_run(run_id, status);
    }
}

/// Cordis service owning `agent_pipelines` lookup and conditional evaluation,
/// injecting `Execute` for downstream execution.
///
/// Pipelines are triggered downstream (no tick loop); `Service::init` merely
/// proves `ReflectService` wiring and returns no guard (pipelines are
/// event-driven via `execute_pipeline` / `execute_pipeline_with_origin`).
pub struct PipelineService {
    pub db: Arc<PostgresClient>,
    pub execution: Arc<Execute>,
    _handle: parking_lot::Mutex<Option<JoinHandle<()>>>,
}

impl PipelineService {
    /// Create a new service with explicit dependencies.
    pub fn new(db: Arc<PostgresClient>, execution: Arc<Execute>) -> Self {
        Self {
            db,
            execution,
            _handle: parking_lot::Mutex::new(None),
        }
    }

    /// Execute a single pipeline by id for a tenant, applying conditional
    /// evaluation against `input` and then delegating to
    /// `ctx.get::<Execute>().run` on a tenant-scoped context.
    ///
    /// Lookup: `agent_pipelines` where `tenant_id=$1 AND id=$2` (enabled check
    /// enforced — disabled pipelines return `Err`).
    pub async fn execute_pipeline(
        &self,
        pipeline_id: &str,
        tenant: &str,
        input: Value,
        ctx: &Arc<Context>,
    ) -> Result<Value, String> {
        let pool = &self.db.pool;
        // Direct lookup by id+tenant (no dedicated store method — use raw query
        // to avoid adding a new store API while still proving `agent_pipelines` ownership).
        let row = sqlx::query(
            "SELECT id, tenant_id, source_agent, target_agent, condition, enabled, created_at, updated_at \
             FROM agent_pipelines WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(pipeline_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("pipeline {pipeline_id} not found for tenant {tenant}"))?;

        use sqlx::Row;
        let pipeline = AgentPipeline {
            id: row.try_get::<String, _>("id").map_err(|e| e.to_string())?,
            tenant_id: row
                .try_get::<String, _>("tenant_id")
                .map_err(|e| e.to_string())?,
            source_agent: row
                .try_get::<String, _>("source_agent")
                .map_err(|e| e.to_string())?,
            target_agent: row
                .try_get::<String, _>("target_agent")
                .map_err(|e| e.to_string())?,
            condition: row
                .try_get::<Option<String>, _>("condition")
                .map_err(|e| e.to_string())?,
            enabled: row
                .try_get::<bool, _>("enabled")
                .map_err(|e| e.to_string())?,
            created_at: row
                .try_get::<i64, _>("created_at")
                .map_err(|e| e.to_string())?,
            updated_at: row
                .try_get::<i64, _>("updated_at")
                .map_err(|e| e.to_string())?,
        };

        if !pipeline.enabled {
            return Err(format!("pipeline {pipeline_id} is disabled"));
        }

        let input_str = match &input {
            Value::String(s) => s.clone(),
            _ => input.to_string(),
        };

        if let Some(condition) = &pipeline.condition
            && !evaluate_condition(condition, &input_str)
        {
            return Err(format!(
                "pipeline {pipeline_id} condition not met: {condition}"
            ));
        }

        // Execute is the only production execution boundary. The field is
        // retained for constructor compatibility, but cannot bypass context
        // isolation or admission.
        let scoped = tenant_scoped_ctx(ctx, tenant);
        let exec: Arc<Execute> = scoped
            .get::<Execute>()
            .ok_or_else(|| "Execute not provided".to_string())?;

        let start = std::time::Instant::now();
        let run_id = uuid::Uuid::new_v4().to_string();
        let pool = self.db.pool.clone();
        let observability: Arc<dyn ares_llm::observability::ObservabilitySink> =
            Arc::new(crate::run_history_observability::RunHistoryObservability {
                pool: pool.clone(),
                run_id: run_id.clone(),
                tenant_id: tenant.to_string(),
                agent_name: pipeline.target_agent.clone(),
            });

        let pre_metadata = AgentRunMetadata {
            session_id: Some(run_id.clone()),
            request_source: Some(PIPELINE_REQUEST_SOURCE.to_string()),
            agent_config_source: Some("execute".to_string()),
            pipeline_id: Some(pipeline.id.clone()),
            ..Default::default()
        };
        // Parent row before the run: `run_llm_calls.run_id` / `run_tool_calls.run_id`
        // and `run_costs.run_id` are all FKs to `agent_runs(id)`, so the row must
        // exist before observability writes anything. Not fatal, for the same
        // reason as in `execute_target_agent`: `agent_runs.tenant_id` is an FK to
        // `tenants`, and a failure here should cost billing detail for this run,
        // not the run itself.
        if let Err(error) = agent_runs::insert_agent_run_with_id_and_metadata(
            &pool,
            &run_id,
            tenant,
            &pipeline.target_agent,
            None,
            "running",
            0,
            0,
            0,
            None,
            "unknown",
            "unknown",
            false,
            Some(&pre_metadata),
        )
        .await
        {
            tracing::warn!(
                error = %error,
                run_id = run_id.as_str(),
                tenant,
                "pipeline: could not pre-insert agent_runs row; per-call cost rows may be dropped"
            );
        }

        let req = AgentRequest {
            agent_name: pipeline.target_agent.clone(),
            message: input_str,
            history: Vec::new(),
            ctx_provider: None,
            run_id: Some(run_id.clone()),
            observability: Some(observability),
            ..Default::default()
        };

        let resp = exec
            .run(&req, &scoped)
            .await
            .map_err(|e| e.to_string())?
            .response;

        crate::run_cost_rollup::spawn_aggregate_run_cost(
            pool,
            run_id,
            tenant.to_string(),
            pipeline.target_agent.clone(),
            start.elapsed().as_millis() as i64,
        );

        // Surface as JSON Value for caller uniformity.
        Ok(serde_json::json!({
            "pipeline_id": pipeline.id,
            "target_agent": pipeline.target_agent,
            "content": resp.content,
            "usage": resp.usage,
        }))
    }
}

// Guard that aborts background task on dispose (kept for symmetry with SchedulerService).
struct PipelineGuard {
    handle: Arc<parking_lot::Mutex<Option<JoinHandle<()>>>>,
}

impl Disposable for PipelineGuard {
    fn dispose(self: Box<Self>) {
        if let Some(h) = self.handle.lock().take() {
            h.abort();
        }
    }
}

impl Service for PipelineService {
    fn name(&self) -> &'static str {
        "PipelineService"
    }

    fn init(&self, ctx: &Arc<Context>) -> cordis::ServiceInitFuture<'_> {
        // Prove ReflectService wiring (no tick loop needed — pipelines are downstream-triggered).
        // Mirror SchedulerService's ensure_notifier/register_dependent pattern so wiring is uniform.
        if let Some(reflect) = ctx.get::<cordis::ReflectService>() {
            use std::any::TypeId;
            let tid = TypeId::of::<PipelineService>();
            let _rx = reflect.ensure_notifier(tid);
            reflect.register_dependent(tid, 1);
            reflect.set_context(ctx);
        }
        // No background loop; return None (no guard needed) but keep handle slot for lifecycle symmetry.
        Box::pin(async move { Ok(None) })
    }
}

pub(crate) const PIPELINE_REQUEST_SOURCE: &str = "pipeline";

pub(crate) fn tenant_scoped_ctx(ctx: &Arc<Context>, tenant_id: &str) -> Arc<Context> {
    crate::tenant_scope(ctx, tenant_id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PipelineUsageRecord {
    pub(crate) tenant_id: String,
    pub(crate) source: &'static str,
    pub(crate) request_count: i32,
    pub(crate) token_count: i64,
    pub(crate) input_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) model_name: Option<String>,
    pub(crate) agent_name: String,
    pub(crate) provider_name: Option<String>,
    pub(crate) success: bool,
    pub(crate) counts_source: Option<String>,
}

/// Maps a completion status to the `success` bind. Only `completed` bills as
/// success; failed runs persist with `success=false` and zeroed counts.
pub(crate) fn pipeline_usage_success(status: &str) -> bool {
    status == "completed"
}

/// Labels token counts: provider-reported when LLM usage is present,
/// locally estimated otherwise (covers estimate_tokens fallback and
/// zeroed failure rows).
pub(crate) fn pipeline_counts_source(usage: Option<&ares_llm::client::TokenUsage>) -> &'static str {
    if usage.is_some() {
        "reported"
    } else {
        "estimated"
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PipelineTargetRunEffects {
    pub(crate) metadata: AgentRunMetadata,
    pub(crate) usage: PipelineUsageRecord,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineOrigin {
    pub(crate) is_catchup: bool,
    pub(crate) schedule_id: Option<String>,
    pub(crate) trigger_id: Option<String>,
}

impl PipelineOrigin {
    pub fn scheduled(schedule_id: String, is_catchup: bool) -> Self {
        Self {
            is_catchup,
            schedule_id: Some(schedule_id),
            trigger_id: None,
        }
    }

    pub fn trigger(trigger_id: String) -> Self {
        Self {
            is_catchup: false,
            schedule_id: None,
            trigger_id: Some(trigger_id),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PipelineRunSnap {
    pub run_id: String,
    pub tenant_id: String,
    pub agent_name: String,
    pub started_at: i64,
    pub status: String,
    pub current_step: i32,
    pub total_steps: i32,
    pub last_update: i64,
    pub tool_name: Option<String>,
    pub model: Option<String>,
    pub is_catchup: bool,
    pub request_source: Option<String>,
    pub pipeline_id: Option<String>,
    pub schedule_id: Option<String>,
    pub trigger_id: Option<String>,
}

pub(crate) fn pipeline_active_run(
    run_id: &str,
    tenant_id: &str,
    agent_name: &str,
    pipeline_id: &str,
    origin: Option<&PipelineOrigin>,
    tool_name: Option<String>,
) -> PipelineRunSnap {
    let now = chrono::Utc::now().timestamp();
    PipelineRunSnap {
        run_id: run_id.to_string(),
        tenant_id: tenant_id.to_string(),
        agent_name: agent_name.to_string(),
        started_at: now,
        status: "running".to_string(),
        current_step: 0,
        total_steps: 0,
        last_update: now,
        tool_name,
        model: None,
        is_catchup: origin.map(|origin| origin.is_catchup).unwrap_or(false),
        request_source: Some(PIPELINE_REQUEST_SOURCE.to_string()),
        pipeline_id: Some(pipeline_id.to_string()),
        schedule_id: origin.and_then(|origin| origin.schedule_id.clone()),
        trigger_id: origin.and_then(|origin| origin.trigger_id.clone()),
    }
}

pub(crate) fn pipeline_target_run_effects(
    pipeline: &AgentPipeline,
    tenant_id: &str,
    run_id: &str,
    origin: Option<&PipelineOrigin>,
    agent_config_source: Option<&str>,
    agent_config_version: Option<String>,
    eruka_context_hit: bool,
    input_tokens: i64,
    output_tokens: i64,
    model_name: &str,
    provider_name: &str,
    status: &str,
    counts_source: Option<String>,
) -> PipelineTargetRunEffects {
    PipelineTargetRunEffects {
        metadata: AgentRunMetadata {
            workspace_id: None,
            session_id: Some(run_id.to_string()),
            request_source: Some(PIPELINE_REQUEST_SOURCE.to_string()),
            product: None,
            agent_config_source: agent_config_source.map(str::to_string),
            agent_config_version,
            eruka_binding_id: None,
            eruka_context_hit,
            eruka_read_count: if eruka_context_hit { 1 } else { 0 },
            eruka_write_count: 0,
            pipeline_id: Some(pipeline.id.clone()),
            schedule_id: origin.and_then(|origin| origin.schedule_id.clone()),
            trigger_id: origin.and_then(|origin| origin.trigger_id.clone()),
            resolved_endpoint: None,
            region: None,
            ..Default::default()
        },
        usage: PipelineUsageRecord {
            tenant_id: tenant_id.to_string(),
            source: PIPELINE_REQUEST_SOURCE,
            request_count: 1,
            token_count: input_tokens + output_tokens,
            input_tokens,
            output_tokens,
            model_name: (model_name != "unknown").then(|| model_name.to_string()),
            agent_name: pipeline.target_agent.clone(),
            provider_name: (provider_name != "unknown").then(|| provider_name.to_string()),
            success: pipeline_usage_success(status),
            counts_source,
        },
    }
}

/// Execute all enabled pipelines originating from `source_agent_name`, passing
/// `source_output` as input to downstream agents. Returns the list of target
/// agent names that were successfully triggered.
pub async fn execute_pipeline(
    source_agent_name: &str,
    source_output: &str,
    tenant_id: &str,
    app_state: &std::sync::Arc<cordis::Context>,
) -> Result<Vec<String>, String> {
    execute_pipeline_with_origin(source_agent_name, source_output, tenant_id, None, app_state).await
}

pub async fn execute_pipeline_with_origin(
    source_agent_name: &str,
    source_output: &str,
    tenant_id: &str,
    origin: Option<PipelineOrigin>,
    app_state: &std::sync::Arc<cordis::Context>,
) -> Result<Vec<String>, String> {
    let __pool_1 = app_state
        .get::<ares_store::TenantDb>()
        .expect("not provided")
        .pool()
        .clone();
    let store = PipelineStore::new(&__pool_1);
    let pipelines = store
        .get_pipelines_for_source(tenant_id, source_agent_name)
        .await
        .map_err(|e| e.to_string())?;

    let mut triggered = Vec::new();
    for pipeline in pipelines {
        if let Some(condition) = &pipeline.condition
            && !evaluate_condition(condition, source_output)
        {
            continue;
        }

        tracing::info!(
            "Executing pipeline: {} -> {} (tenant {})",
            source_agent_name,
            pipeline.target_agent,
            tenant_id
        );

        match execute_target_agent(
            &pipeline,
            source_output,
            tenant_id,
            origin.as_ref(),
            app_state,
        )
        .await
        {
            Ok(_) => triggered.push(pipeline.target_agent.clone()),
            Err(e) => tracing::error!(
                "Pipeline target {} failed for tenant {}: {}",
                pipeline.target_agent,
                tenant_id,
                e
            ),
        }
    }
    emit_pipeline_fanout_completed(app_state, source_agent_name, tenant_id, &triggered);
    Ok(triggered)
}

/// Fire-and-forget `pipeline.step.started` emission; missing event bus is a
/// no-op and the fan-out path never waits on handlers.
fn emit_pipeline_step_started(
    ctx: &std::sync::Arc<cordis::Context>,
    pipeline_id: &str,
    target_agent: &str,
    tenant_id: &str,
    run_id: &str,
) {
    let Some(events) = ctx.get::<cordis::EventsService>() else {
        return;
    };
    let payload = cordis::PipelineStepStartedPayload {
        pipeline_id: pipeline_id.to_string(),
        target_agent: target_agent.to_string(),
        tenant_id: tenant_id.to_string(),
        run_id: run_id.to_string(),
    };
    tokio::spawn(async move {
        let _ = events
            .dispatch_typed::<cordis::PipelineStepStartedEvent>(&payload)
            .await;
    });
}

/// Fire-and-forget `pipeline.step.finished` emission after status resolution.
fn emit_pipeline_step_finished(
    ctx: &std::sync::Arc<cordis::Context>,
    pipeline_id: &str,
    target_agent: &str,
    tenant_id: &str,
    status: &str,
    duration_ms: u64,
    error: Option<String>,
) {
    let Some(events) = ctx.get::<cordis::EventsService>() else {
        return;
    };
    let payload = cordis::PipelineStepFinishedPayload {
        pipeline_id: pipeline_id.to_string(),
        target_agent: target_agent.to_string(),
        tenant_id: tenant_id.to_string(),
        status: status.to_string(),
        duration_ms,
        error,
    };
    tokio::spawn(async move {
        let _ = events
            .dispatch_typed::<cordis::PipelineStepFinishedEvent>(&payload)
            .await;
    });
}

/// Fire-and-forget `pipeline.fanout.completed` emission at fan-out end.
fn emit_pipeline_fanout_completed(
    ctx: &std::sync::Arc<cordis::Context>,
    source_agent: &str,
    tenant_id: &str,
    triggered: &[String],
) {
    let Some(events) = ctx.get::<cordis::EventsService>() else {
        return;
    };
    let payload = cordis::PipelineFanoutCompletedPayload {
        source_agent: source_agent.to_string(),
        tenant_id: tenant_id.to_string(),
        triggered: triggered.to_vec(),
    };
    tokio::spawn(async move {
        let _ = events
            .dispatch_typed::<cordis::PipelineFanoutCompletedEvent>(&payload)
            .await;
    });
}

async fn execute_target_agent(
    pipeline: &AgentPipeline,
    source_output: &str,
    tenant_id: &str,
    origin: Option<&PipelineOrigin>,
    app_state: &std::sync::Arc<cordis::Context>,
) -> Result<(), String> {
    use crate::context_provider::AgentRuntimeContext;

    let pool = app_state
        .get::<ares_store::TenantDb>()
        .ok_or_else(|| "TenantDb not provided".to_string())?
        .pool()
        .clone();
    let scoped = tenant_scoped_ctx(app_state, tenant_id);
    let exec = app_state
        .get::<Execute>()
        .ok_or_else(|| "Execute not provided".to_string())?;
    let start = std::time::Instant::now();
    let run_id = uuid::Uuid::new_v4().to_string();

    // A skill is identified from tenant configuration, but execution still
    // crosses Execute::run. The marker is request-local and cannot leak into
    // another tenant's context.
    let skill_id =
        ares_store::tenant_agents::get_tenant_agent(&pool, tenant_id, &pipeline.target_agent)
            .await
            .ok()
            .and_then(|record| {
                record
                    .config
                    .get("skill_id")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            });

    let skill_run = skill_id.is_some();
    let request_ctx = if let Some(skill_id) = skill_id {
        scoped.with_intercept(crate::execution::SkillDispatch::new(
            skill_id,
            tenant_id,
            serde_json::json!({"message": source_output}),
            &run_id,
        ))
    } else {
        scoped.clone()
    };

    let mut runtime_context = AgentRuntimeContext::new(
        tenant_id.to_string(),
        pipeline.target_agent.clone(),
        PIPELINE_REQUEST_SOURCE,
    );
    runtime_context.session_id = Some(run_id.clone());
    let eruka_context = app_state
        .get::<crate::ContextProviderHandle>()
        .map(|provider| provider.0.clone());
    let eruka_context = match eruka_context {
        Some(provider) => provider.get_context_for_run(&runtime_context).await,
        None => None,
    };
    let eruka_context_hit = eruka_context.is_some();
    let effective_message = eruka_context
        .as_deref()
        .map(|context| format_message_with_context(context, source_output))
        .unwrap_or_else(|| source_output.to_string());

    let observability: Arc<dyn ares_llm::observability::ObservabilitySink> =
        Arc::new(crate::run_history_observability::RunHistoryObservability {
            pool: pool.clone(),
            run_id: run_id.clone(),
            tenant_id: tenant_id.to_string(),
            agent_name: pipeline.target_agent.clone(),
        });

    let req = AgentRequest {
        agent_name: pipeline.target_agent.clone(),
        message: effective_message.clone(),
        history: Vec::new(),
        ctx_provider: None,
        run_id: Some(run_id.clone()),
        observability: Some(observability),
        ..Default::default()
    };

    let pre_metadata = pipeline_target_run_effects(
        pipeline,
        tenant_id,
        &run_id,
        origin,
        Some("execute"),
        None,
        eruka_context_hit,
        0,
        0,
        "unknown",
        "unknown",
        "running",
        None,
    )
    .metadata;
    // Insert the parent row before the run so observability can write
    // `run_llm_calls`/`run_tool_calls`, whose `run_id` is an FK to
    // `agent_runs(id)`. A failure here must not abort the run or suppress the
    // boundary events below: `agent_runs.tenant_id` is itself an FK to
    // `tenants`, so a tenant with no row (a scenario several callers create
    // deliberately, and which the pipeline tests exercise) would otherwise
    // fail before `pipeline.step.started` is ever emitted. Log and continue;
    // the post-run update path reports the run's real outcome.
    if let Err(error) = agent_runs::insert_agent_run_with_id_and_metadata(
        &pool,
        &run_id,
        tenant_id,
        &pipeline.target_agent,
        None,
        "running",
        0,
        0,
        0,
        None,
        "unknown",
        "unknown",
        false,
        Some(&pre_metadata),
    )
    .await
    {
        tracing::warn!(
            error = %error,
            run_id = run_id.as_str(),
            tenant_id,
            "pipeline: could not pre-insert agent_runs row; per-call cost rows may be dropped"
        );
    }

    track_start(
        app_state,
        &run_id,
        tenant_id,
        &pipeline.target_agent,
        Some(PIPELINE_REQUEST_SOURCE),
    );
    emit_pipeline_step_started(
        app_state,
        &pipeline.id,
        &pipeline.target_agent,
        tenant_id,
        &run_id,
    );
    let run_ctx = if skill_run { &request_ctx } else { &scoped };
    let execution = exec
        .run(&req, run_ctx)
        .await
        .map_err(|error| error.to_string());
    let duration_ms = start.elapsed().as_millis() as u64;

    let (
        status,
        error_msg,
        input_tokens,
        output_tokens,
        model_name,
        provider_name,
        // The target's own response text. `agent_runs` has no column for it, and
        // downstream fan-out is driven by the *caller's* `source_output`, not by
        // this. Kept in the tuple so the `match` arms stay symmetric.
        _output,
        counts_source,
        residency,
    ) = match execution {
        Ok(result) => {
            let source = pipeline_counts_source(result.response.usage.as_ref()).to_string();
            // Where the provider that answered sends its calls (a fallback's when a fallback
            // answered). A skill run has no `metadata`: its steps resolve providers inside
            // `Llm`, so it records NULL.
            let residency = result
                .response
                .metadata
                .as_ref()
                .map(|metadata| metadata.residency.clone())
                .unwrap_or_default();
            let (input, output) = llm_token_counts_u64(
                result.response.usage.as_ref(),
                &effective_message,
                &result.response.content,
            );
            let model = result
                .response
                .metadata
                .as_ref()
                .map(|metadata| metadata.model_name.clone())
                .unwrap_or_else(|| "unknown".to_string());
            let provider = result
                .response
                .metadata
                .as_ref()
                .map(|metadata| metadata.provider_name.clone())
                .unwrap_or_else(|| "unknown".to_string());
            track_finish(app_state, &run_id, "completed");
            (
                "completed",
                None,
                input as i64,
                output as i64,
                model,
                provider,
                result.response.content,
                source,
                residency,
            )
        }
        Err(error) => {
            track_finish(app_state, &run_id, "error");
            (
                "failed",
                Some(error),
                0,
                0,
                "unknown".to_string(),
                "unknown".to_string(),
                String::new(),
                "estimated".to_string(),
                // Nothing answered: no endpoint and no region (the row says `unknown` too).
                ares_llm::client::Residency::none(),
            )
        }
    };

    emit_pipeline_step_finished(
        app_state,
        &pipeline.id,
        &pipeline.target_agent,
        tenant_id,
        status,
        duration_ms,
        error_msg.clone(),
    );

    let effects = pipeline_target_run_effects(
        pipeline,
        tenant_id,
        &run_id,
        origin,
        Some("execute"),
        None,
        eruka_context_hit,
        input_tokens,
        output_tokens,
        &model_name,
        &provider_name,
        status,
        Some(counts_source.clone()),
    );
    let mut metadata = effects.metadata;
    metadata.resolved_endpoint = residency.resolved_endpoint().map(str::to_string);
    metadata.region = residency.region().map(str::to_string);
    let usage = effects.usage;

    sqlx::query(
        "UPDATE agent_runs
         SET status = $2, input_tokens = $3, output_tokens = $4,
             duration_ms = $5, error = $6, model_name = $7, provider_name = $8,
             resolved_endpoint = $9, region = $10
         WHERE id = $1",
    )
    .bind(&run_id)
    .bind(status)
    .bind(input_tokens)
    .bind(output_tokens)
    .bind(duration_ms as i64)
    .bind(error_msg.as_deref())
    .bind(&model_name)
    .bind(&provider_name)
    .bind(metadata.resolved_endpoint.as_deref())
    .bind(metadata.region.as_deref())
    .execute(&pool)
    .await
    .map_err(|error| error.to_string())?;

    crate::run_cost_rollup::spawn_aggregate_run_cost(
        pool.clone(),
        run_id.clone(),
        tenant_id.to_string(),
        pipeline.target_agent.clone(),
        duration_ms as i64,
    );

    let usage_pool = pool.clone();
    let usage_duration_ms = duration_ms as i64;
    tokio::spawn(async move {
        let _ = sqlx::query(
            "INSERT INTO usage_events (id, tenant_id, source, request_count, token_count, input_tokens, output_tokens, model_name, agent_name, provider_name, success, counts_source, duration_ms, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(usage.tenant_id)
        .bind(usage.source)
        .bind(usage.request_count)
        .bind(usage.token_count)
        .bind(usage.input_tokens)
        .bind(usage.output_tokens)
        .bind(usage.model_name)
        .bind(usage.agent_name)
        .bind(usage.provider_name)
        .bind(usage.success)
        .bind(usage.counts_source)
        .bind(usage_duration_ms)
        .bind(chrono::Utc::now().timestamp())
        .execute(&usage_pool)
        .await;
    });

    if let Some(error) = error_msg {
        return Err(format!("Agent execution failed: {error}"));
    }
    Ok(())
}

/// Evaluate a simple string condition against an agent output.
///
/// Supported syntax:
/// - `output.contains("X")`
/// - `output.starts_with("X")`
/// - `output.ends_with("X")`
/// - `output == "X"`
/// - `output != "X"`
///
/// Falls back to a plain substring check if the expression does not match any
/// of the above patterns.
pub fn evaluate_condition(condition: &str, output: &str) -> bool {
    let condition = condition.trim();
    if condition.is_empty() {
        return true;
    }

    if let Some(inner) = condition.strip_prefix("output.contains(\"")
        && let Some(val) = inner.strip_suffix("\")")
    {
        return output.contains(val);
    }
    if let Some(inner) = condition.strip_prefix("output.starts_with(\"")
        && let Some(val) = inner.strip_suffix("\")")
    {
        return output.starts_with(val);
    }
    if let Some(inner) = condition.strip_prefix("output.ends_with(\"")
        && let Some(val) = inner.strip_suffix("\")")
    {
        return output.ends_with(val);
    }
    if let Some(inner) = condition.strip_prefix("output == \"")
        && let Some(val) = inner.strip_suffix("\"")
    {
        return output == val;
    }
    if let Some(inner) = condition.strip_prefix("output != \"")
        && let Some(val) = inner.strip_suffix("\"")
    {
        return output != val;
    }

    // Fallback: treat as simple substring check
    output.contains(condition)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_scoped_ctx_sets_isolate_label() {
        use std::any::TypeId;
        let root = Context::new_root();
        let scoped = tenant_scoped_ctx(&root, "acme");
        // Execute is the shared engine: no realm label, always resolvable.
        assert_eq!(
            scoped
                .isolate_label(TypeId::of::<crate::Execute>())
                .as_deref(),
            None,
        );
        assert_eq!(
            scoped
                .isolate_label(TypeId::of::<ares_tools::Tools>())
                .as_deref(),
            Some("acme"),
        );
        assert!(root.isolate_label(TypeId::of::<crate::Execute>()).is_none());
    }

    #[test]
    fn test_evaluate_condition() {
        assert!(evaluate_condition(
            "output.contains(\"hello\")",
            "hello world"
        ));
        assert!(!evaluate_condition(
            "output.contains(\"xyz\")",
            "hello world"
        ));
        assert!(evaluate_condition(
            "output.starts_with(\"hello\")",
            "hello world"
        ));
        assert!(evaluate_condition(
            "output.ends_with(\"world\")",
            "hello world"
        ));
        assert!(evaluate_condition("output == \"hello\"", "hello"));
        assert!(!evaluate_condition("output == \"hello\"", "hello world"));
        assert!(evaluate_condition("output != \"foo\"", "hello"));
        assert!(evaluate_condition("hello", "hello world")); // fallback
    }

    #[test]
    fn test_evaluate_condition_empty() {
        assert!(evaluate_condition("", "anything"));
    }

    #[test]
    fn test_evaluate_condition_json_output() {
        let json = r#"{"status":"success","result":"completed"}"#;
        assert!(evaluate_condition("output.contains(\"success\")", json));
        assert!(!evaluate_condition("output.contains(\"failure\")", json));
        assert!(evaluate_condition("output.starts_with(\"{\")", json));
        assert!(evaluate_condition("output.ends_with(\"}\")", json));
        assert!(evaluate_condition("output != \"\"", json));
    }

    #[test]
    fn pipeline_target_run_effects_preserve_scheduled_origin() {
        let pipeline = AgentPipeline {
            id: "pipeline-1".to_string(),
            tenant_id: "tenant-1".to_string(),
            source_agent: "source".to_string(),
            target_agent: "target".to_string(),
            condition: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
        };
        let origin = PipelineOrigin::scheduled("schedule-1".to_string(), true);

        let effects = pipeline_target_run_effects(
            &pipeline,
            "tenant-1",
            "run-1",
            Some(&origin),
            Some("tenant-db"),
            Some("v1".to_string()),
            false,
            1,
            2,
            "model",
            "provider",
            "completed",
            Some("reported".to_string()),
        );

        assert_eq!(effects.metadata.request_source.as_deref(), Some("pipeline"));
        assert_eq!(effects.metadata.pipeline_id.as_deref(), Some("pipeline-1"));
        assert_eq!(effects.metadata.schedule_id.as_deref(), Some("schedule-1"));
        assert_eq!(effects.metadata.trigger_id, None);
        assert!(effects.usage.success);
        assert_eq!(effects.usage.counts_source.as_deref(), Some("reported"));
    }

    #[test]
    fn pipeline_usage_success_maps_completed_only() {
        assert!(pipeline_usage_success("completed"));
        assert!(!pipeline_usage_success("failed"));
        assert!(!pipeline_usage_success("error"));
        assert!(!pipeline_usage_success("cancelled"));
        assert_eq!(pipeline_counts_source(None), "estimated");
    }

    #[test]
    fn pipeline_failed_effects_persist_zeroed_counts_as_failure() {
        let pipeline = AgentPipeline {
            id: "pipeline-1".to_string(),
            tenant_id: "tenant-1".to_string(),
            source_agent: "source".to_string(),
            target_agent: "target".to_string(),
            condition: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
        };
        let effects = pipeline_target_run_effects(
            &pipeline,
            "tenant-1",
            "run-1",
            None,
            Some("execute"),
            None,
            false,
            0,
            0,
            "unknown",
            "unknown",
            "failed",
            Some("estimated".to_string()),
        );
        assert!(!effects.usage.success);
        assert_eq!(effects.usage.token_count, 0);
        assert_eq!(effects.usage.counts_source.as_deref(), Some("estimated"));
    }

    #[test]
    fn pipeline_active_run_preserves_scheduled_origin() {
        let origin = PipelineOrigin::scheduled("schedule-1".to_string(), true);
        let run = pipeline_active_run(
            "run-1",
            "tenant-1",
            "target",
            "pipeline-1",
            Some(&origin),
            None,
        );

        assert!(run.is_catchup);
        assert_eq!(run.request_source.as_deref(), Some("pipeline"));
        assert_eq!(run.pipeline_id.as_deref(), Some("pipeline-1"));
        assert_eq!(run.schedule_id.as_deref(), Some("schedule-1"));
        assert_eq!(run.trigger_id, None);
    }

    #[test]
    fn pipeline_active_run_preserves_trigger_origin() {
        let origin = PipelineOrigin::trigger("trigger-1".to_string());
        let run = pipeline_active_run(
            "run-1",
            "tenant-1",
            "target",
            "pipeline-1",
            Some(&origin),
            Some("skill:child".to_string()),
        );

        assert!(!run.is_catchup);
        assert_eq!(run.pipeline_id.as_deref(), Some("pipeline-1"));
        assert_eq!(run.schedule_id, None);
        assert_eq!(run.trigger_id.as_deref(), Some("trigger-1"));
        assert_eq!(run.tool_name.as_deref(), Some("skill:child"));
    }

    #[test]
    fn pipeline_target_run_effects_preserve_trigger_origin() {
        let pipeline = AgentPipeline {
            id: "pipeline-1".to_string(),
            tenant_id: "tenant-1".to_string(),
            source_agent: "source".to_string(),
            target_agent: "target".to_string(),
            condition: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
        };
        let origin = PipelineOrigin::trigger("trigger-1".to_string());

        let effects = pipeline_target_run_effects(
            &pipeline,
            "tenant-1",
            "run-1",
            Some(&origin),
            Some("tenant-db"),
            Some("v1".to_string()),
            false,
            1,
            2,
            "model",
            "provider",
            "completed",
            Some("estimated".to_string()),
        );

        assert_eq!(effects.metadata.pipeline_id.as_deref(), Some("pipeline-1"));
        assert_eq!(effects.metadata.schedule_id, None);
        assert_eq!(effects.metadata.trigger_id.as_deref(), Some("trigger-1"));
        assert!(effects.usage.success);
    }

    /// Phase 5 engine choreography: drive the REAL fan-out path and observe
    /// `pipeline.step.started`, `pipeline.step.finished`, and
    /// `pipeline.fanout.completed` on the Cordis event bus.
    #[tokio::test(flavor = "multi_thread")]
    async fn pipeline_boundary_events_emitted_around_step_and_fanout() {
        let pool = ares_test_support::pool().await;

        let app_state = Context::new_root();
        app_state.provide(cordis::EventsService::new());
        app_state.provide(ares_store::TenantDb::new(Arc::new(PostgresClient {
            pool: pool.clone(),
        })));
        app_state.provide(crate::Execute::new());
        let mut rx = app_state
            .get::<cordis::EventsService>()
            .expect("events service provided")
            .subscribe();

        // Fresh slate for this test's unique prefix, then seed one enabled
        // pipeline whose target fails fast (no LLM configured).
        sqlx::query("DELETE FROM agent_pipelines WHERE source_agent LIKE 'src-agent-t5%'")
            .execute(&pool)
            .await
            .expect("pre-cleanup pipelines");
        sqlx::query(
            "INSERT INTO agent_pipelines \
             (id, tenant_id, source_agent, target_agent, condition, enabled, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, NULL, TRUE, 0, 0)",
        )
        .bind("t5-pipe-seeded")
        .bind("tenant-t5-pipe")
        .bind("src-agent-t5")
        .bind("target-t5")
        .execute(&pool)
        .await
        .expect("seed pipeline row");

        let fanned = execute_pipeline_with_origin(
            "src-agent-t5",
            "{\"ok\":true}",
            "tenant-t5-pipe",
            None,
            &app_state,
        )
        .await;
        // The fan-out itself succeeds regardless of the target's own outcome
        // (with no LLM configured the engine may still answer via a fallback);
        // boundary events must fire either way.
        let _triggered = fanned.expect("fan-out ok");

        async fn next_named(
            rx: &mut tokio::sync::broadcast::Receiver<(String, serde_json::Value)>,
            name: &str,
        ) -> serde_json::Value {
            loop {
                let (event, payload) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                        .await
                        .expect("timed out waiting for event")
                        .expect("broadcast channel open");
                if event == name {
                    return payload;
                }
            }
        }

        let started = next_named(&mut rx, "pipeline.step.started").await;
        assert_eq!(started["pipeline_id"], "t5-pipe-seeded");
        assert_eq!(started["target_agent"], "target-t5");
        assert_eq!(started["tenant_id"], "tenant-t5-pipe");
        assert!(
            started["run_id"]
                .as_str()
                .map(|r| !r.is_empty())
                .unwrap_or(false),
            "started payload carries the run id: {started}"
        );

        let finished = next_named(&mut rx, "pipeline.step.finished").await;
        assert_eq!(finished["pipeline_id"], "t5-pipe-seeded");
        assert_eq!(finished["target_agent"], "target-t5");
        let status = finished["status"].as_str().expect("status string");
        assert!(
            status == "completed" || status == "failed",
            "terminal step status, got: {finished}"
        );
        if status == "failed" {
            assert!(
                finished["error"].is_string(),
                "failure recorded: {finished}"
            );
        } else {
            assert!(
                finished["error"].is_null(),
                "success has no error: {finished}"
            );
        }

        // Second pass with no matching pipelines: fan-out still completes and
        // reports an empty triggered list. Skip the first run's own
        // fanout.completed by matching on the unique source agent.
        sqlx::query("DELETE FROM agent_pipelines WHERE source_agent LIKE 'src-agent-t5%'")
            .execute(&pool)
            .await
            .expect("mid-cleanup pipelines");
        let empty = execute_pipeline_with_origin(
            "src-agent-t5-empty",
            "{\"ok\":true}",
            "tenant-t5-pipe",
            None,
            &app_state,
        )
        .await;
        assert_eq!(empty.expect("empty fan-out ok"), Vec::<String>::new());

        loop {
            let (event, payload) =
                tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                    .await
                    .expect("timed out waiting for fanout.completed")
                    .expect("broadcast channel open");
            if event != "pipeline.fanout.completed"
                || payload["source_agent"] != "src-agent-t5-empty"
            {
                continue;
            }
            assert_eq!(payload["tenant_id"], "tenant-t5-pipe");
            assert_eq!(payload["triggered"], serde_json::json!([]));
            break;
        }

        // Keep the shared ares_test DB clean for the rest of the suite.
        sqlx::query("DELETE FROM agent_pipelines WHERE source_agent LIKE 'src-agent-t5%'")
            .execute(&pool)
            .await
            .expect("cleanup pipelines");
        sqlx::query("DELETE FROM agent_runs WHERE tenant_id LIKE 'tenant-t5-%'")
            .execute(&pool)
            .await
            .expect("cleanup agent_runs");
        sqlx::query("DELETE FROM usage_events WHERE tenant_id LIKE 'tenant-t5-%'")
            .execute(&pool)
            .await
            .expect("cleanup usage_events");
    }
}

/// Origin metadata for a downstream pipeline run (HTTP/trigger fan-out).
#[async_trait::async_trait]
pub trait PipelineFanout: Send + Sync {
    async fn execute_with_origin(
        &self,
        source_agent: &str,
        source_output: &str,
        tenant_id: &str,
        origin: Option<PipelineOrigin>,
        ctx: &std::sync::Arc<cordis::Context>,
    ) -> Result<Vec<String>, String>;
}

/// Type-erased pipeline fan-out provided on the Cordis context.
pub struct PipelineFanoutHandle {
    inner: std::sync::Arc<dyn PipelineFanout>,
}

impl PipelineFanoutHandle {
    pub fn new(inner: std::sync::Arc<dyn PipelineFanout>) -> Self {
        Self { inner }
    }

    pub async fn execute_with_origin(
        &self,
        source_agent: &str,
        source_output: &str,
        tenant_id: &str,
        origin: Option<PipelineOrigin>,
        ctx: &std::sync::Arc<cordis::Context>,
    ) -> Result<Vec<String>, String> {
        self.inner
            .execute_with_origin(source_agent, source_output, tenant_id, origin, ctx)
            .await
    }
}

impl cordis::Service for PipelineFanoutHandle {
    fn name(&self) -> &'static str {
        "pipeline_fanout"
    }
}

struct FnPipelineFanout;

#[async_trait::async_trait]
impl PipelineFanout for FnPipelineFanout {
    async fn execute_with_origin(
        &self,
        source_agent: &str,
        source_output: &str,
        tenant_id: &str,
        origin: Option<PipelineOrigin>,
        ctx: &std::sync::Arc<cordis::Context>,
    ) -> Result<Vec<String>, String> {
        execute_pipeline_with_origin(source_agent, source_output, tenant_id, origin, ctx).await
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PipelineConfig {}

pub struct PipelinePlugin;

fn inject_or_get<T: cordis::Service + 'static>(
    ctx: &std::sync::Arc<cordis::Context>,
) -> Result<std::sync::Arc<T>, cordis::CordisError> {
    if let Some(v) = ctx.get::<T>() {
        return Ok(v);
    }
    Ok(tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(ctx.inject::<T>())
    }))
}

impl cordis::Plugin for PipelinePlugin {
    type Config = PipelineConfig;
    type Provides = PipelineService;

    fn apply(
        &self,
        ctx: &std::sync::Arc<cordis::Context>,
        _config: Self::Config,
    ) -> Result<std::sync::Arc<Self::Provides>, cordis::CordisError> {
        ctx.provide(PipelineFanoutHandle::new(std::sync::Arc::new(
            FnPipelineFanout,
        )));
        let execution = inject_or_get::<crate::Execute>(ctx)?;
        let db = inject_or_get::<ares_store::PostgresClient>(ctx)?;
        Ok(std::sync::Arc::new(PipelineService::new(db, execution)))
    }
}
