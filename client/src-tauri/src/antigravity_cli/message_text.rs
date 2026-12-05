use std::fmt;

// agy can end a failed generation with an ordinary message chunk and end_turn.
// Only recognize the CLI's standalone final line. A quotation in a JSON value,
// or the same line followed by the model's explanation, is still answer text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TerminalNotice {
    text: &'static str,
    pub(crate) status: u16,
    pub(crate) code: &'static str,
    pub(crate) fault_domain: &'static str,
}

const NOTICES: &[TerminalNotice] = &[
    TerminalNotice {
        text: "⚠ RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota).",
        status: 429,
        code: "rate_limited",
        fault_domain: "upstream_provider",
    },
    TerminalNotice {
        text: "⚠ There was a network issue connecting to the server, please try again.",
        status: 502,
        code: "agy_connection_failed",
        fault_domain: "transport",
    },
    TerminalNotice {
        text: "⚠ Agent execution terminated due to error.",
        status: 502,
        code: "agy_execution_failed",
        fault_domain: "unknown",
    },
];

impl fmt::Display for TerminalNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Antigravity CLI: {}", self.text)
    }
}

impl std::error::Error for TerminalNotice {}

#[derive(Default)]
pub(crate) struct MessageText {
    held: String,
    mid_line: bool,
}

impl MessageText {
    // Keep only a possible notice across ACP chunks. Ordinary tokens can be
    // delivered immediately, even if the model never writes a newline.
    pub(crate) fn push(&mut self, delta: &str) -> String {
        let mut text = std::mem::take(&mut self.held);
        text.push_str(delta);
        let trimmed = text.trim_end_matches([' ', '\t', '\r', '\n']);
        let line = trimmed.rsplit('\n').next().unwrap_or_default();
        let start = trimmed.len() - line.len();
        let at_line_start = start > 0 || !self.mid_line;
        let hold_from = if at_line_start && NOTICES.iter().any(|n| n.text.starts_with(line)) {
            text[..start].trim_end_matches(['\r', '\n']).len()
        } else {
            text.len()
        };
        // One fixed CLI line with its surrounding CRLFs fits here. A large
        // whitespace-only model response must keep flowing with bounded memory.
        if text.len() - hold_from <= 256 {
            self.held = text.split_off(hold_from);
        }
        if !text.is_empty() {
            self.mid_line = !text.ends_with('\n');
        }
        text
    }

    pub(crate) fn finish(&mut self, end_turn: bool) -> Result<String, TerminalNotice> {
        let held = std::mem::take(&mut self.held);
        if end_turn && let Some(notice) = NOTICES.iter().find(|n| n.text == held.trim()) {
            return Err(*notice);
        }
        Ok(held)
    }
}
