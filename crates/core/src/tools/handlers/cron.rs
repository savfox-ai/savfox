use std::str::FromStr;

use async_trait::async_trait;
use serde::Deserialize;

use crate::function_tool::{FunctionCallError, model_err};
use crate::tools::context::{ToolInvocation, ToolOutput, ToolPayload};
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::{ToolHandler, ToolKind};

pub struct CronHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CronArgs {
    schedule: String,
}

#[async_trait]
impl ToolHandler for CronHandler {
    fn kind(&self) -> ToolKind {
        ToolKind::Function
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolOutput, FunctionCallError> {
        let ToolInvocation { payload, .. } = invocation;

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return model_err("cron handler received unsupported payload");
            }
        };

        let args: CronArgs = parse_arguments(&arguments)?;

        let schedule = jiff_cron::Schedule::from_str(args.schedule.trim())
            .or_else(|err| model_err(format!("invalid cron schedule: {err}")))?;

        let upcoming: Vec<String> = schedule
            .upcoming(jiff02::tz::TimeZone::UTC)
            .take(5)
            .map(|dt| dt.timestamp().to_string())
            .collect();

        Ok(ToolOutput::ok(
            serde_json::json!({
                "schedule": args.schedule,
                "next_runs": upcoming,
            })
            .to_string(),
        ))
    }
}

#[test]
fn preview_rejects_legacy_mutations_and_command_strings() {
    assert!(serde_json::from_str::<CronArgs>(r#"{"schedule":"0 0 * * * *"}"#).is_ok());
    for extra in ["command", "action", "name"] {
        let input = serde_json::json!({"schedule":"0 0 * * * *", (extra):"add"});
        assert!(serde_json::from_value::<CronArgs>(input).is_err());
    }
}
