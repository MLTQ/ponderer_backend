//! Preserve conversational roles and keep the authorized request last and verbatim.
use crate::database::ChatMessage;
use crate::tools::agentic::Message;
use std::collections::HashSet;

pub fn text_message(role: &str, content: String) -> Message {
    Message {
        role: role.into(),
        content: Some(content),
        tool_calls: None,
        tool_call_id: None,
    }
}

pub fn scaffold_echo(text: &str) -> bool {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = normalized.strip_prefix("Got it. ").unwrap_or(&normalized);
    stripped == "Respond directly to the operator. Use tools when useful. If you use tools, verify results before answering."
        || stripped == "Reply directly to the operator in one response. Use tools when useful, verify results, and then stop."
}

pub fn failure_notice(error_chain: &str) -> String {
    format!(
        "This turn stopped because the model call failed. Error: {}. Check the model connection before retrying.",
        super::truncate_for_event(error_chain, 500)
    )
}

pub fn visible_assistant_text(content: &str) -> String {
    let mut text = content.to_string();
    for tag in [
        "tool_calls",
        "thinking",
        "media",
        "turn_control",
        "concerns",
    ] {
        let start = format!("[{tag}]");
        let end = format!("[/{tag}]");
        while let Some(from) = text.find(&start) {
            let to = text[from + start.len()..]
                .find(&end)
                .map(|offset| from + start.len() + offset + end.len())
                .unwrap_or(text.len());
            text.replace_range(from..to, "");
        }
    }
    text.trim().to_string()
}

pub fn conversation_history(history: &[ChatMessage], pending: &[ChatMessage]) -> Vec<Message> {
    let pending_ids: HashSet<&str> = pending.iter().map(|m| m.id.as_str()).collect();
    history
        .iter()
        .filter_map(|m| {
            if pending_ids.contains(m.id.as_str()) {
                return None;
            }
            let (role, content) = match m.role.as_str() {
                "operator" => ("user", m.content.clone()),
                "agent" => ("assistant", visible_assistant_text(&m.content)),
                _ => return None,
            };
            // Do not reinforce an already-saved harness echo on the next request.
            if content.is_empty() || (role == "assistant" && scaffold_echo(&content)) {
                return None;
            }
            Some(text_message(role, content))
        })
        .collect()
}

pub fn operator_text(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn contextual_history(context: &str, history: &[Message]) -> Vec<Message> {
    let mut messages = Vec::new();
    let trimmed = context.trim();
    if !trimmed.is_empty() {
        // Keep structured harness context readable as a system context message rather than
        // JSON-escaping it into a synthetic user turn (which breaks user/assistant alternation
        // and degrades local-model comprehension of plugin guidance and handoff notes).
        messages.push(text_message(
            "system",
            format!("Working context for this conversation:\n\n{trimmed}"),
        ));
    }
    messages.extend_from_slice(history);
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failure_notice_includes_truncated_error_details() {
        let notice = failure_notice("LLM API 503: upstream unavailable");
        assert!(notice.contains("LLM API 503: upstream unavailable"));
        assert!(notice.contains("Check the model connection before retrying."));
    }
    fn message(id: &str, role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            id: id.into(),
            conversation_id: "one".into(),
            role: role.into(),
            content: content.into(),
            created_at: chrono::Utc::now(),
            processed: true,
            turn_id: None,
        }
    }
    #[test]
    fn preserves_roles_unicode_and_exact_current_request_once() {
        let current = message("3", "operator", "  How do you feel?\n灯 {{char}}  ");
        let history = conversation_history(
            &[
                message("1", "operator", "Call the lighthouse Cobalt."),
                message(
                    "2",
                    "agent",
                    "Cobalt it is.\n[tool_calls]\nprivate artifact\n[/tool_calls]",
                ),
                current.clone(),
            ],
            &[current.clone()],
        );
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[1].role, "assistant");
        assert_eq!(history[1].content.as_deref(), Some("Cobalt it is."));
        assert_eq!(
            operator_text(&[current]),
            "  How do you feel?\n灯 {{char}}  "
        );
    }
    #[test]
    fn context_is_readable_system_context_and_saved_scaffold_echo_is_filtered() {
        let echo = "Got it. Respond directly to the operator. Use tools when useful. If you use tools, verify results before answering.";
        let history = conversation_history(
            &[message("1", "agent", echo), message("2", "operator", echo)],
            &[],
        );
        assert_eq!(history.len(), 1); // A real operator quotation must remain intact.
        assert_eq!(history[0].role, "user");
        let compiled = contextual_history("## Working Memory\n- Likes tea", &history);
        assert_eq!(compiled[0].role, "system");
        assert!(compiled[0]
            .content
            .as_ref()
            .unwrap()
            .contains("## Working Memory\n- Likes tea"));
        assert_eq!(compiled[1].role, "user");
    }
}
