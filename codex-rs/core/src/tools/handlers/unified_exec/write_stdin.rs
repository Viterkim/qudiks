use crate::function_tool::FunctionCallError;
use crate::tools::context::AbortedToolOutput;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::LiveEnvironmentResolver;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutor;
use crate::tools::sandboxing::ToolError;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::WriteStdinInteractionEvent;
use crate::unified_exec::WriteStdinRequest;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use std::collections::BTreeMap;

use super::super::shell_spec::ShellToolContext;
use super::super::shell_spec::create_write_stdin_tool;
use super::post_unified_exec_tool_use_payload;

#[derive(Debug, Deserialize)]
struct WriteStdinArgs {
    #[serde(default)]
    chars: String,
    #[serde(default = "super::default_write_stdin_yield_time_ms")]
    yield_time_ms: u64,
    #[serde(default)]
    max_output_tokens: Option<usize>,
}

impl WriteStdinArgs {
    fn parse(payload: &ToolPayload) -> Result<Self, FunctionCallError> {
        let ToolPayload::Function { arguments } = payload else {
            return Err(FunctionCallError::RespondToModel(
                "write_stdin handler received unsupported payload".to_string(),
            ));
        };
        parse_arguments(arguments)
    }
}

#[derive(Debug, Deserialize)]
struct GrokWriteBashArgs {
    #[serde(rename = "shellId")]
    shell_id: i32,
    #[serde(default)]
    input: String,
    #[serde(default)]
    delay: Option<f64>,
}

pub struct WriteStdinHandler;

impl ToolExecutor<ToolInvocation> for WriteStdinHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("write_stdin")
    }

    fn spec(&self) -> ToolSpec {
        create_write_stdin_tool(ShellToolContext::Direct)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

pub struct GrokWriteBashHandler;

impl ToolExecutor<ToolInvocation> for GrokWriteBashHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("write_bash")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "write_bash".to_string(),
            description: "Write input to or poll a running bash session.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::from([
                    (
                        "shellId".to_string(),
                        JsonSchema::integer(Some(
                            "The shell session identifier returned by bash.".to_string(),
                        )),
                    ),
                    (
                        "input".to_string(),
                        JsonSchema::string(Some(
                            "Text or keyboard input to send. Omit to poll.".to_string(),
                        )),
                    ),
                    (
                        "delay".to_string(),
                        JsonSchema::integer(Some(
                            "Seconds to wait for output before returning.".to_string(),
                        )),
                    ),
                ]),
                Some(vec!["shellId".to_string()]),
                Some(false.into()),
            ),
            output_schema: None,
        })
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, mut invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "write_bash handler received unsupported payload".to_string(),
                ));
            };
            let args: GrokWriteBashArgs = parse_arguments(arguments)?;
            let yield_time_ms = args
                .delay
                .map(|seconds| seconds.clamp(1.0, 300.0) as u64 * 1_000)
                .unwrap_or_else(|| if args.input.is_empty() { 5_000 } else { 250 });
            invocation.payload = ToolPayload::Function {
                arguments: serde_json::to_string(&serde_json::json!({
                    "session_id": args.shell_id,
                    "chars": args.input,
                    "yield_time_ms": yield_time_ms,
                }))
                .map_err(|err| FunctionCallError::Fatal(err.to_string()))?,
            };
            WriteStdinHandler.handle_call(invocation).await
        })
    }
}

impl WriteStdinHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            payload,
            environments,
            ..
        } = invocation;
        let turn = step_context.turn.clone();

        let ToolEnvironments::Terminal(terminal) = environments else {
            return Err(FunctionCallError::Fatal(
                "write_stdin requires a terminal session".to_string(),
            ));
        };
        let args = WriteStdinArgs::parse(&payload)?;
        let started = std::time::Instant::now();
        let context = UnifiedExecContext::new(
            session.clone(),
            step_context,
            cancellation_token,
            call_id.into(),
        );
        let result = session
            .services
            .unified_exec_manager
            .write_stdin(
                &context,
                WriteStdinRequest {
                    terminal: &terminal,
                    input: &args.chars,
                    yield_time_ms: args.yield_time_ms,
                    max_output_tokens: args.max_output_tokens,
                    truncation_policy: context
                        .step_context
                        .settings
                        .model_info
                        .truncation_policy
                        .into(),
                    interaction_event: Some(WriteStdinInteractionEvent {
                        session: &session,
                        turn: &turn,
                    }),
                },
            )
            .await;
        let message = match result {
            Ok(response) => return Ok(boxed_tool_output(response)),
            Err(UnifiedExecError::Cancelled) => {
                let secs = started.elapsed().as_secs_f32().max(0.1);
                return Ok(boxed_tool_output(AbortedToolOutput::user(secs)));
            }
            Err(UnifiedExecError::StdinApproval(ToolError::Rejected(reason))) => {
                format!("write_stdin rejected: {reason}")
            }
            Err(UnifiedExecError::StdinApproval(ToolError::Codex(err))) => {
                format!("write_stdin approval failed: {err}")
            }
            Err(err) => format!("write_stdin failed: {err}"),
        };
        Err(FunctionCallError::RespondToModel(message))
    }
}

impl CoreToolRuntime for WriteStdinHandler {
    fn code_mode_spec(&self) -> Option<ToolSpec> {
        Some(create_write_stdin_tool(ShellToolContext::CodeMode))
    }

    fn live_environment_resolver(&self) -> Option<LiveEnvironmentResolver> {
        Some(super::terminal_session_for_input)
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }

    fn pre_tool_use_payload(&self, _invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        // `write_stdin` is transport for an existing exec session. Empty writes
        // are background polls, and non-empty writes continue a command that
        // already ran PreToolUse as Bash, so do not emit a second pre hook here.
        None
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        // A `write_stdin` poll can observe final completion for the original
        // `exec_command`; emit that command's matching Bash PostToolUse.
        post_unified_exec_tool_use_payload(invocation, result)
    }
}

impl CoreToolRuntime for GrokWriteBashHandler {
    fn live_environment_resolver(&self) -> Option<LiveEnvironmentResolver> {
        Some(super::terminal_session_for_input)
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }

    fn pre_tool_use_payload(&self, _invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        None
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        post_unified_exec_tool_use_payload(invocation, result)
    }
}
