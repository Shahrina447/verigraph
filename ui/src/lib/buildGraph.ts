/**
 * Convert GraphData into React Flow nodes and edges.
 * Uses a simple force-like layout: nodes arranged in concentric rings by kind.
 */
import type { Node as RFNode, Edge as RFEdge } from "@xyflow/react";
import type { GraphData, GraphNode, GraphEdge } from "@/types/graph";
import { NODE_COLOR, EDGE_COLOR } from "./colors";

export interface NodeData extends Record<string, unknown> {
  label: string;
  kind: string;
  qualified_name: string;
  file_path: string;
  start_line: number;
  end_line: number;
  inbound_count: number;
  outbound_count: number;
  color: string;
}

export function buildFlowGraph(
  data: GraphData,
  showConfigs: boolean,
  semanticOnly: boolean
): { nodes: RFNode<NodeData>[]; edges: RFEdge[] } {
  const filteredNodes = data.nodes.filter(
    (n) => showConfigs || n.kind !== "config"
  );

  // Group nodes by kind for layout
  const byKind: Record<string, GraphNode[]> = {};
  for (const n of filteredNodes) {
    if (!byKind[n.kind]) byKind[n.kind] = [];
    byKind[n.kind].push(n);
  }

  // Assign positions: each kind gets a row, nodes spread horizontally
  const KIND_ORDER = ["file", "class", "func", "config"];
  const H_SPACING = 220;
  const V_SPACING = 140;

  const posMap = new Map<string, { x: number; y: number }>();
  KIND_ORDER.forEach((kind, rowIdx) => {
    const group = byKind[kind] ?? [];
    const totalW = (group.length - 1) * H_SPACING;
    group.forEach((n, colIdx) => {
      posMap.set(n.id, {
        x: colIdx * H_SPACING - totalW / 2,
        y: rowIdx * V_SPACING,
      });
    });
  });

  const nodes: RFNode<NodeData>[] = filteredNodes.map((n) => ({
    id: n.id,
    type: "graphNode",
    position: posMap.get(n.id) ?? { x: 0, y: 0 },
    data: {
      label: n.name,
      kind: n.kind,
      qualified_name: n.qualified_name,
      file_path: n.file_path,
      start_line: n.start_line,
      end_line: n.end_line,
      inbound_count: n.inbound_count,
      outbound_count: n.outbound_count,
      color: NODE_COLOR[n.kind],
    },
  }));

  const nodeIds = new Set(filteredNodes.map((n) => n.id));
  const seen = new Set<string>();

  const edges: RFEdge[] = data.edges
    .filter((e) => {
      if (!nodeIds.has(e.src_id) || !nodeIds.has(e.dst_id)) return false;
      if (semanticOnly && e.source_tier === "meta") return false;
      const key = `${e.src_id}→${e.dst_id}`;
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    })
    .map((e) => ({
      id: `${e.src_id}→${e.dst_id}`,
      source: e.src_id,
      target: e.dst_id,
      animated: e.source_tier === "scip",
      style: {
        stroke: EDGE_COLOR[e.source_tier],
        strokeWidth: e.kind === "inherits" ? 2 : 1,
        strokeDasharray: e.source_tier === "scip" ? "6 3" : undefined,
      },
      label: e.kind,
      labelStyle: { fontSize: 9, fill: "#64748b" },
      labelBgStyle: { fill: "#1a1d27" },
      data: { kind: e.kind, tier: e.source_tier, confidence: e.confidence },
    }));

  return { nodes, edges };
}
