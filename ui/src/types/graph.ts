export type NodeKind = "file" | "class" | "func" | "config";
export type EdgeKind =
  | "calls"
  | "imports"
  | "symbol_import"
  | "inherits"
  | "configures";
export type SourceTier = "ast_scope" | "scip" | "meta";

export interface GraphNode {
  id: string;
  kind: NodeKind;
  name: string;
  qualified_name: string;
  file_path: string;
  start_line: number;
  end_line: number;
  inbound_count: number;
  outbound_count: number;
}

export interface GraphEdge {
  src_id: string;
  dst_id: string;
  kind: EdgeKind;
  source_tier: SourceTier;
  confidence: number;
  call_line?: number;
}

export interface GraphData {
  nodes: GraphNode[];
  edges: GraphEdge[];
}

export interface SliceNode {
  id: string;
  kind: string;
  qualified_name: string;
  file_path: string;
  start_line: number;
  end_line: number;
  hop: number;
  direction: string;
  zoom: "L0" | "L1" | "L2";
  tokens: number;
  content: string;
}

export interface SliceResult {
  target_id: string;
  budget_tokens: number;
  used_tokens: number;
  dropped_neighbors: number;
  nodes: SliceNode[];
}

export interface SearchHit {
  node_id: string;
  kind: NodeKind;
  qualified_name: string;
  file_path: string;
  start_line: number;
}
