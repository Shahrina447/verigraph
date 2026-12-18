use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ZoomLevel {
    /// Signature only (lowest token cost)
    L0,
    /// Signature + docstring / contract
    L1,
    /// Full source body sliced from disk via [start_byte..end_byte]
    L2,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlicedNode {
    pub id: String,
    pub kind: String,
    pub qualified_name: String,
    pub file_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub hop: usize,
    pub direction: String, // "target", "callee", "caller", "parent", "import"
    pub zoom: ZoomLevel,
    pub tokens: usize,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContextSlice {
    pub target_id: String,
    pub budget_tokens: usize,
    pub used_tokens: usize,
    pub dropped_neighbors: usize,
    pub nodes: Vec<SlicedNode>,
}

/// Fast local token estimator (~4 chars per token for code).
/// Deterministic and zero-latency for real-time MCP responses.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    (text.len() + 3) / 4
}

impl ContextSlice {
    /// Render the packed subgraph as compact Markdown for LLM prompts.
    pub fn to_markdown(&self) -> String {
        let mut out = format!(
            "# Verigraph Context Slice: `{}`\n\n- **Token budget:** {} / {} used ({} neighbors omitted)\n\n",
            self.target_id, self.used_tokens, self.budget_tokens, self.dropped_neighbors
        );

        for n in &self.nodes {
            let zoom_tag = match n.zoom {
                ZoomLevel::L0 => "L0:sig",
                ZoomLevel::L1 => "L1:contract",
                ZoomLevel::L2 => "L2:source",
            };
            out.push_str(&format!(
                "## [{}] {} `{}` ({}:{}-{})\n```python\n{}\n```\n\n",
                zoom_tag,
                n.direction,
                n.qualified_name,
                n.file_path,
                n.start_line,
                n.end_line,
                n.content.trim_end()
            ));
        }

        out
    }
}