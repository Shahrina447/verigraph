"use client";
import { memo } from "react";
import { Handle, Position } from "@xyflow/react";
import type { NodeData } from "@/lib/buildGraph";
import { KIND_LABEL } from "@/lib/colors";
import type { NodeKind } from "@/types/graph";

interface Props {
  data: NodeData;
  selected: boolean;
}

function GraphNode({ data, selected }: Props) {
  return (
    <div
      style={{ borderColor: selected ? "#a5b4fc" : data.color }}
      className={`
        relative px-3 py-2 rounded-lg border-2 bg-[#1a1d27]
        min-w-[120px] max-w-[180px] cursor-pointer select-none
        transition-shadow
        ${selected ? "shadow-lg shadow-indigo-500/30" : "shadow-sm shadow-black/40"}
      `}
    >
      {/* Top handle */}
      <Handle type="target" position={Position.Top} style={{ background: data.color, border: "none", width: 8, height: 8 }} />

      {/* Kind badge */}
      <span
        className="absolute -top-2.5 left-2 text-[9px] font-bold uppercase tracking-widest px-1 rounded"
        style={{ background: data.color, color: "#0f1117" }}
      >
        {KIND_LABEL[data.kind as NodeKind] ?? data.kind}
      </span>

      {/* Name */}
      <p className="text-xs font-semibold text-slate-100 truncate">{data.label}</p>

      {/* File */}
      <p className="text-[9px] text-slate-500 truncate mt-0.5">{data.file_path}</p>

      {/* Degree */}
      <div className="flex gap-2 mt-1.5">
        <span className="text-[9px] text-cyan-400">↓{data.inbound_count}</span>
        <span className="text-[9px] text-amber-400">↑{data.outbound_count}</span>
      </div>

      {/* Bottom handle */}
      <Handle type="source" position={Position.Bottom} style={{ background: data.color, border: "none", width: 8, height: 8 }} />
    </div>
  );
}

export default memo(GraphNode);
