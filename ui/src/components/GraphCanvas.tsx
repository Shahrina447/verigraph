"use client";
import { useCallback, useMemo } from "react";
import {
  ReactFlow,
  Background,
  Controls,
  MiniMap,
  useNodesState,
  useEdgesState,
  BackgroundVariant,
  type Node,
  type Edge,
  type NodeMouseHandler,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";

import { buildFlowGraph, type NodeData } from "@/lib/buildGraph";
import GraphNode from "./GraphNode";
import type { GraphData } from "@/types/graph";
import { NODE_COLOR } from "@/lib/colors";
import type { NodeKind } from "@/types/graph";

const nodeTypes = { graphNode: GraphNode };

interface Props {
  data: GraphData;
  query: string;
  semanticOnly: boolean;
  showConfigs: boolean;
  onNodeClick: (nodeId: string, attrs: Record<string, unknown>) => void;
}

export default function GraphCanvas({
  data,
  query,
  semanticOnly,
  showConfigs,
  onNodeClick,
}: Props) {
  const { nodes: initialNodes, edges: initialEdges } = useMemo(
    () => buildFlowGraph(data, showConfigs, semanticOnly),
    [data, showConfigs, semanticOnly]
  );

  const [nodes, setNodes, onNodesChange] = useNodesState(initialNodes);
  const [edges, , onEdgesChange] = useEdgesState(initialEdges);

  // Sync when filters change
  useMemo(() => {
    const { nodes: n, edges: e } = buildFlowGraph(data, showConfigs, semanticOnly);
    setNodes(n);
  }, [data, showConfigs, semanticOnly]);

  // Dim nodes that don't match search
  const visibleNodes = useMemo(() => {
    if (!query.trim()) return nodes;
    const q = query.toLowerCase();
    return nodes.map((n) => {
      const d = n.data as NodeData;
      const match =
        d.label.toLowerCase().includes(q) ||
        d.qualified_name.toLowerCase().includes(q);
      return {
        ...n,
        style: {
          ...n.style,
          opacity: match ? 1 : 0.15,
        },
      };
    });
  }, [nodes, query]);

  const handleNodeClick: NodeMouseHandler = useCallback(
    (_, node: Node) => {
      onNodeClick(node.id, node.data as Record<string, unknown>);
    },
    [onNodeClick]
  );

  return (
    <ReactFlow
      nodes={visibleNodes}
      edges={edges}
      onNodesChange={onNodesChange}
      onEdgesChange={onEdgesChange}
      onNodeClick={handleNodeClick}
      nodeTypes={nodeTypes}
      fitView
      fitViewOptions={{ padding: 0.2 }}
      style={{ background: "#0f1117" }}
      proOptions={{ hideAttribution: true }}
    >
      <Background
        variant={BackgroundVariant.Dots}
        gap={24}
        size={1}
        color="#2a2d3a"
      />
      <Controls
        style={{ background: "#1a1d27", border: "1px solid #2a2d3a" }}
      />
      <MiniMap
        style={{ background: "#1a1d27", border: "1px solid #2a2d3a" }}
        nodeColor={(n) => NODE_COLOR[(n.data as NodeData).kind as NodeKind] ?? "#64748b"}
        maskColor="rgba(15,17,23,0.7)"
      />
    </ReactFlow>
  );
}
