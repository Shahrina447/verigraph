import type { NodeKind, SourceTier } from "@/types/graph";

export const NODE_COLOR: Record<NodeKind, string> = {
  file:   "#64748b",
  class:  "#f59e0b",
  func:   "#22d3ee",
  config: "#34d399",
};

export const NODE_SIZE: Record<NodeKind, number> = {
  file: 6, class: 8, func: 5, config: 4,
};

export const EDGE_COLOR: Record<SourceTier, string> = {
  ast_scope: "#6366f1",
  scip:      "#f472b6",
  meta:      "#34d399",
};

export const KIND_LABEL: Record<NodeKind, string> = {
  file: "File", class: "Class", func: "Function", config: "Config",
};
