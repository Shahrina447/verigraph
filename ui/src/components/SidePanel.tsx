"use client";
import { X, ExternalLink, Zap, ArrowDownToLine, ArrowUpFromLine, GitBranch } from "lucide-react";
import { NODE_COLOR, KIND_LABEL } from "@/lib/colors";
import type { NodeKind, SliceResult } from "@/types/graph";

interface NodeAttrs {
  id: string;
  kind: NodeKind;
  qualified_name: string;
  file_path: string;
  start_line: number;
  end_line: number;
  inbound_count: number;
  outbound_count: number;
}

interface Props {
  node: NodeAttrs | null;
  slice: SliceResult | null;
  loadingSlice: boolean;
  naiveTokens: number | null;
  onClose: () => void;
}

export default function SidePanel({ node, slice, loadingSlice, naiveTokens, onClose }: Props) {
  if (!node) return null;

  const color = NODE_COLOR[node.kind];
  const reduction = naiveTokens && slice
    ? Math.round((1 - slice.used_tokens / naiveTokens) * 100)
    : null;

  return (
    <aside className="w-80 shrink-0 bg-[#1a1d27] border-l border-[#2a2d3a] flex flex-col overflow-hidden">
      {/* Header */}
      <div className="flex items-start justify-between px-4 py-3 border-b border-[#2a2d3a]">
        <div className="min-w-0">
          <div className="flex items-center gap-2 mb-0.5">
            <span
              className="w-2.5 h-2.5 rounded-full shrink-0"
              style={{ background: color }}
            />
            <span className="text-xs text-slate-400 uppercase tracking-wide">
              {KIND_LABEL[node.kind]}
            </span>
          </div>
          <h2 className="text-sm font-semibold text-slate-100 truncate">
            {node.qualified_name.split(".").pop() ?? node.qualified_name}
          </h2>
          <p className="text-xs text-slate-500 truncate">{node.qualified_name}</p>
        </div>
        <button
          onClick={onClose}
          className="ml-2 p-1 rounded hover:bg-white/5 text-slate-400"
        >
          <X className="w-4 h-4" />
        </button>
      </div>

      <div className="flex-1 overflow-y-auto">
        {/* Meta */}
        <Section title="Location">
          <Row label="File" value={node.file_path} mono />
          <Row label="Lines" value={`${node.start_line}–${node.end_line}`} />
        </Section>

        {/* Connectivity */}
        <Section title="Connectivity">
          <div className="flex gap-4">
            <StatBadge
              icon={<ArrowDownToLine className="w-3.5 h-3.5" />}
              label="callers"
              value={node.inbound_count}
              color="#22d3ee"
            />
            <StatBadge
              icon={<ArrowUpFromLine className="w-3.5 h-3.5" />}
              label="callees"
              value={node.outbound_count}
              color="#f59e0b"
            />
          </div>
        </Section>

        {/* Token savings */}
        <Section title="Token Budget">
          {loadingSlice ? (
            <p className="text-xs text-slate-500 animate-pulse">Loading slice…</p>
          ) : slice ? (
            <div className="space-y-2">
              {/* Bar */}
              <div className="relative h-5 bg-[#0f1117] rounded overflow-hidden">
                <div
                  className="absolute inset-y-0 left-0 bg-indigo-600 rounded"
                  style={{ width: `${(slice.used_tokens / slice.budget_tokens) * 100}%` }}
                />
                <span className="absolute inset-0 flex items-center justify-center text-xs font-mono text-white">
                  {slice.used_tokens} / {slice.budget_tokens} tokens
                </span>
              </div>

              {naiveTokens && (
                <div className="flex items-center gap-1.5 text-xs text-emerald-400">
                  <Zap className="w-3.5 h-3.5" />
                  <span>
                    <strong>{reduction}%</strong> reduction vs naive (
                    {naiveTokens.toLocaleString()} raw tokens)
                  </span>
                </div>
              )}

              <p className="text-xs text-slate-500">
                {slice.nodes.length} nodes packed ·{" "}
                {slice.dropped_neighbors} dropped
              </p>
            </div>
          ) : (
            <p className="text-xs text-slate-500">Click a node to load slice.</p>
          )}
        </Section>

        {/* Slice content */}
        {slice && slice.nodes.length > 0 && (
          <Section title="Context Nodes">
            <ul className="space-y-1.5">
              {slice.nodes.slice(0, 12).map((n) => (
                <li key={n.id} className="flex items-start gap-2 text-xs">
                  <span className="text-slate-500 w-10 shrink-0 text-right">
                    {n.zoom}
                  </span>
                  <span className="text-slate-300 truncate">{n.qualified_name}</span>
                  <span className="text-slate-600 shrink-0">{n.tokens}t</span>
                </li>
              ))}
            </ul>
          </Section>
        )}
      </div>
    </aside>
  );
}

function Section({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <div className="px-4 py-3 border-b border-[#2a2d3a]">
      <h3 className="text-xs font-medium text-slate-400 uppercase tracking-wide mb-2">
        {title}
      </h3>
      {children}
    </div>
  );
}

function Row({ label, value, mono }: { label: string; value: string; mono?: boolean }) {
  return (
    <div className="flex justify-between gap-2 text-xs mb-1">
      <span className="text-slate-500 shrink-0">{label}</span>
      <span className={`text-slate-300 truncate text-right ${mono ? "font-mono" : ""}`}>
        {value}
      </span>
    </div>
  );
}

function StatBadge({
  icon, label, value, color,
}: {
  icon: React.ReactNode;
  label: string;
  value: number;
  color: string;
}) {
  return (
    <div className="flex items-center gap-1.5">
      <span style={{ color }}>{icon}</span>
      <span className="text-slate-200 font-semibold text-sm">{value}</span>
      <span className="text-slate-500 text-xs">{label}</span>
    </div>
  );
}
