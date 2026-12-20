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
    pub target_ids: Vec<String>,
    pub budget_tokens: usize,
    pub used_tokens: usize,
    pub dropped_neighbors: usize,
    pub nodes: Vec<SlicedNode>,
}

pub fn estimate_tokens_heuristic(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    (text.len() + 3) / 4
}

pub fn estimate_tokens(text: &str) -> usize {
    count_tokens(text)
}

#[cfg(feature = "exact-tokens")]
pub fn count_tokens(text: &str) -> usize {
    use std::sync::LazyLock;
    use tiktoken_rs::{CoreBPE, cl100k_base};

    static BPE: LazyLock<CoreBPE> =
        LazyLock::new(|| cl100k_base().expect("failed to load cl100k_base"));

    BPE.encode_with_special_tokens(text).len()
}

#[cfg(not(feature = "exact-tokens"))]
pub fn count_tokens(text: &str) -> usize {
    estimate_tokens_heuristic(text)
}

impl ContextSlice {
    /// Render the packed subgraph as compact Markdown for LLM prompts.
    pub fn to_markdown(&self) -> String {
        let targets = if self.target_ids.is_empty() {
            self.target_id.clone()
        } else {
            self.target_ids.join("`, `")
        };
        let mut out = format!(
            "# Verigraph Context Slice: `{}`\n\n- **Token budget:** {} / {} used ({} neighbors omitted)\n\n",
            targets, self.used_tokens, self.budget_tokens, self.dropped_neighbors
        );

        for n in &self.nodes {
            let zoom_tag = match n.zoom {
                ZoomLevel::L0 => "L0:sig",
                ZoomLevel::L1 => "L1:contract",
                ZoomLevel::L2 => "L2:source",
            };
            let lang = if n.file_path.ends_with(".tsx") || n.file_path.ends_with(".jsx") {
                "tsx"
            } else if n.file_path.ends_with(".ts") {
                "ts"
            } else if n.file_path.ends_with(".js")
                || n.file_path.ends_with(".mjs")
                || n.file_path.ends_with(".cjs")
            {
                "js"
            } else if n.file_path.ends_with(".rs") {
                "rust"
            } else {
                "python"
            };
            out.push_str(&format!(
                "## [{}] {} `{}` ({}:{}-{})\n```{}\n{}\n```\n\n",
                zoom_tag,
                n.direction,
                n.qualified_name,
                n.file_path,
                n.start_line,
                n.end_line,
                lang,
                n.content.trim_end()
            ));
        }

        out
    }
}

#[cfg(all(test, feature = "exact-tokens"))]
mod tests {
    use super::*;

    #[test]
    fn compare_heuristic_vs_cl100k() {
        let sample = std::fs::read_to_string("src/requests/adapters.py")
            .unwrap_or_else(|_| "def send(self, request, stream=False):\n    return None\n".into());

        let est = estimate_tokens_heuristic(&sample);
        let exact = count_tokens(&sample);
        let diff_pct = if exact == 0 {
            0.0
        } else {
            ((exact as f64 - est as f64) / exact as f64) * 100.0
        };
        println!("len/4 est = {est} | cl100k_base = {exact} | diff = {diff_pct:+.1}%");
    }
}
