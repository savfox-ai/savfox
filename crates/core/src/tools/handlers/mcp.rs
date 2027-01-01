use std::sync::Arc;

use async_trait::async_trait;
use savfox_protocol::mcp::CallToolResult;
use savfox_protocol::openai_models::InputModality;
use serde_json::{Value, json};

use crate::features::Feature;
use crate::function_tool::{FunctionCallError, model_err};
use crate::mcp_tool_call::handle_mcp_tool_call;
use crate::tools::context::{ToolInvocation, ToolOutput, ToolPayload};
use crate::tools::registry::{ToolHandler, ToolKind};

pub struct McpHandler;

#[async_trait]
impl ToolHandler for McpHandler {
    fn kind(&self) -> ToolKind {
        ToolKind::Mcp
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolOutput, FunctionCallError> {
        let ToolInvocation {
            session,
            turn,
            call_id,
            payload,
            ..
        } = invocation;

        let payload = match payload {
            ToolPayload::Mcp {
                server,
                tool,
                raw_arguments,
            } => (server, tool, raw_arguments),
            _ => {
                return model_err("mcp handler received unsupported payload");
            }
        };

        let (server, tool, raw_arguments) = payload;
        let arguments_str = raw_arguments;

        let response = handle_mcp_tool_call(
            Arc::clone(&session),
            turn.as_ref(),
            call_id.clone(),
            server,
            tool,
            arguments_str,
        )
        .await;

        match response {
            savfox_protocol::models::ResponseInputItem::McpToolCallOutput { result, .. } => {
                let mut result = result;
                if turn
                    .client
                    .config()
                    .features
                    .enabled(Feature::McpMixedOutput)
                    && let Ok(output) = &mut result
                {
                    let supports_images = turn
                        .client
                        .get_model_info()
                        .input_modalities
                        .contains(&InputModality::Image);
                    prepare_mixed_output(output, supports_images);
                }
                Ok(ToolOutput::Mcp { result })
            }
            savfox_protocol::models::ResponseInputItem::FunctionCallOutput { output, .. } => {
                let savfox_protocol::models::FunctionCallOutputPayload {
                    content,
                    content_items,
                    success,
                } = output;
                Ok(ToolOutput::Function {
                    content,
                    content_items,
                    success,
                })
            }
            _ => model_err("mcp handler received unexpected response variant"),
        }
    }
}

/// Adapt the model-facing result after the original tool event has been emitted.
/// Structured-only replies keep their existing compact representation.
fn prepare_mixed_output(result: &mut CallToolResult, supports_images: bool) {
    let Some(data) = result.structured_content.as_ref().filter(|v| !v.is_null()) else {
        return;
    };
    let success = result.is_error != Some(true);
    result.content.retain(|block| {
        if block["type"] == "image" && !supports_images {
            return false;
        }
        let plain = block["type"] == "text" && block.as_object().is_some_and(|o| o.len() == 2);
        !(success
            && plain
            && block["text"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .as_ref()
                == Some(data))
    });
    if !result.content.is_empty() {
        result
            .content
            .insert(0, json!({"type":"text", "text":data.to_string()}));
        result.structured_content = None;
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use savfox_protocol::models::FunctionCallOutputPayload;

    use super::*;

    fn output() -> CallToolResult {
        CallToolResult {
            content: vec![
                json!({"type":"text","text":"{ \"n\": 1 }"}),
                json!({"type":"text","text":"caption"}),
                json!({"type":"image","mimeType":"image/png","data":"AA=="}),
            ],
            structured_content: Some(json!({"n":1})),
            is_error: None,
            meta: None,
        }
    }

    #[test]
    fn mixed_output_preserves_order_and_serializes_json_before_the_image() {
        let mut result = output();
        prepare_mixed_output(&mut result, true);
        let payload = FunctionCallOutputPayload::from(&result);
        assert_eq!(
            serde_json::to_value(payload).expect("serialize"),
            json!([
                {"type":"input_text","text":"{\"n\":1}"},
                {"type":"input_text","text":"caption"},
                {"type":"input_image","image_url":"data:image/png;base64,AA=="}
            ])
        );
    }

    #[test]
    fn mixed_output_keeps_errors_annotations_and_plain_json() {
        let mut result = output();
        result.content.remove(1);
        prepare_mixed_output(&mut result, false);
        assert_eq!(result.structured_content, Some(json!({"n":1})));
        assert!(result.content.is_empty());
        for failed in [true, false] {
            let mut result = output();
            result.is_error = Some(failed);
            if !failed {
                result.content[0]["annotations"] = json!({"priority":1});
            }
            prepare_mixed_output(&mut result, false);
            assert_eq!(result.content.len(), 3);
            assert_eq!(result.content[2]["text"], "caption");
            assert_eq!(
                FunctionCallOutputPayload::from(&result).success,
                Some(!failed)
            );
        }
    }
}
