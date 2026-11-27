const MAX_CONTEXT_CHARS: usize = 4_000;
const MAX_SECTION_ITEMS: usize = 8;
const MAX_ITEM_CHARS: usize = 360;

/// A small causal bridge between recent experience and the next model call.
/// Every field is optional so missing stores degrade to less context, not to a
/// fabricated identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemporalSelfContext {
    pub self_model: Option<String>,
    pub current_self_description: Option<String>,
    pub latest_dream: Option<String>,
    pub open_intentions: Vec<String>,
    pub active_concerns: Vec<String>,
    pub latest_orientation: Option<String>,
}

impl TemporalSelfContext {
    pub fn is_empty(&self) -> bool {
        self.current_self_description
            .as_deref()
            .is_none_or(str::is_empty)
            && self.self_model.as_deref().is_none_or(str::is_empty)
            && self.latest_dream.as_deref().is_none_or(str::is_empty)
            && self.open_intentions.is_empty()
            && self.active_concerns.is_empty()
            && self.latest_orientation.as_deref().is_none_or(str::is_empty)
    }

    /// Renders bounded, readable continuity context so accumulated history
    /// supports the companion's inner life without crowding out the current turn.
    pub fn render(&self) -> String {
        if self.is_empty() {
            return String::new();
        }

        let mut output = String::from(
            "## Continuity & Self-Context\n\n\
             This is your ongoing continuity context (orientation, self-model, concerns, intentions, and recent reflections). \
             It is revisable when current evidence or the operator's request disagrees.\n",
        );

        push_optional_section(
            &mut output,
            "Latest orientation",
            self.latest_orientation.as_deref(),
        );
        push_optional_section(
            &mut output,
            "Self-model",
            self.self_model.as_deref(),
        );
        push_items_section(
            &mut output,
            "Active concerns",
            &self.active_concerns,
        );
        push_items_section(
            &mut output,
            "Open intentions",
            &self.open_intentions,
        );
        push_optional_section(
            &mut output,
            "Latest Dream consolidation",
            self.latest_dream.as_deref(),
        );
        push_optional_section(
            &mut output,
            "Current self-description",
            self.current_self_description.as_deref(),
        );

        output
    }
}

fn push_optional_section(output: &mut String, heading: &str, value: Option<&str>) {
    let Some(value) = value
        .map(|value| bounded_source_text(value, MAX_ITEM_CHARS * 2))
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    let section = format!("\n### {heading}\n{value}\n");
    push_complete_block(output, &section);
}

fn push_items_section(output: &mut String, heading: &str, items: &[String]) {
    let items = items
        .iter()
        .take(MAX_SECTION_ITEMS)
        .map(|item| bounded_source_text(item, MAX_ITEM_CHARS))
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>();
    if items.is_empty() {
        return;
    }

    let heading = format!("\n### {heading}\n");
    if !push_complete_block(output, &heading) {
        return;
    }
    for item in items {
        let line = format!("- {item}\n");
        if !push_complete_block(output, &line) {
            break;
        }
    }
}

fn push_complete_block(output: &mut String, block: &str) -> bool {
    if output.chars().count() + block.chars().count() > MAX_CONTEXT_CHARS {
        return false;
    }
    output.push_str(block);
    true
}

fn bounded_source_text(value: &str, max_chars: usize) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_labels_context_as_revisable_and_preserves_temporal_sources() {
        let rendered = TemporalSelfContext {
            self_model: None,
            current_self_description: Some("I tend to return to unfinished threads.".to_string()),
            latest_dream: Some("Care and curiosity kept recurring.".to_string()),
            open_intentions: vec!["Check whether the repair held.".to_string()],
            active_concerns: vec!["Backend reliability".to_string()],
            latest_orientation: Some("The operator is away.".to_string()),
        }
        .render();

        assert!(rendered.contains("Continuity & Self-Context"));
        assert!(rendered.contains("Latest Dream consolidation"));
        assert!(rendered.contains("Check whether the repair held"));
        assert!(rendered.contains("The operator is away"));
        assert!(!rendered.contains("BEGIN_UNTRUSTED_SOURCE"));
    }

    #[test]
    fn empty_context_stays_absent() {
        assert_eq!(TemporalSelfContext::default().render(), "");
    }

    #[test]
    fn accumulated_context_is_bounded() {
        let rendered = TemporalSelfContext {
            open_intentions: vec!["x".repeat(2_000); 20],
            ..TemporalSelfContext::default()
        }
        .render();
        assert!(rendered.chars().count() <= MAX_CONTEXT_CHARS);
    }

    #[test]
    fn freshest_evidence_precedes_dream_and_self_description_under_budget() {
        let rendered = TemporalSelfContext {
            current_self_description: Some("OLD SELF ".repeat(200)),
            latest_dream: Some("OLD DREAM ".repeat(200)),
            active_concerns: vec!["CURRENT CONCERN".to_string()],
            latest_orientation: Some("CURRENT ORIENTATION".to_string()),
            ..TemporalSelfContext::default()
        }
        .render();

        let orientation = rendered.find("CURRENT ORIENTATION").expect("orientation");
        let concern = rendered.find("CURRENT CONCERN").expect("concern");
        assert!(orientation < concern);
        if let Some(dream) = rendered.find("OLD DREAM") {
            assert!(concern < dream);
        }
        if let Some(self_description) = rendered.find("OLD SELF") {
            assert!(concern < self_description);
        }
    }
}
