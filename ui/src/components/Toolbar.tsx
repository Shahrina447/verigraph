"use client";
import { Search, ToggleLeft, ToggleRight, Settings2 } from "lucide-react";
import clsx from "clsx";

interface Props {
  query: string;
  onQuery: (q: string) => void;
  semanticOnly: boolean;
  onSemanticOnly: (v: boolean) => void;
  showConfigs: boolean;
  onShowConfigs: (v: boolean) => void;
  useMock: boolean;
  onUseMock: (v: boolean) => void;
  nodeCount: number;
  edgeCount: number;
}

export default function Toolbar({
  query, onQuery,
  semanticOnly, onSemanticOnly,
  showConfigs, onShowConfigs,
  useMock, onUseMock,
  nodeCount, edgeCount,
}: Props) {
  return (
    <header className="flex items-center gap-3 px-4 py-2 bg-[#1a1d27] border-b border-[#2a2d3a] shrink-0">
      {/* Logo */}
      <span className="text-indigo-400 font-bold text-lg tracking-tight mr-2">
        verigraph
      </span>

      {/* Search box */}
      <div className="relative flex-1 max-w-sm">
        <Search className="absolute left-2.5 top-1/2 -translate-y-1/2 w-4 h-4 text-slate-400" />
        <input
          className="w-full bg-[#0f1117] border border-[#2a2d3a] rounded-md pl-9 pr-3 py-1.5 text-sm text-slate-200 placeholder:text-slate-500 focus:outline-none focus:border-indigo-500"
          placeholder="Search symbol…"
          value={query}
          onChange={(e) => onQuery(e.target.value)}
        />
      </div>

      {/* Stats */}
      <span className="text-xs text-slate-500 hidden sm:block">
        {nodeCount} nodes · {edgeCount} edges
      </span>

      <div className="flex-1" />

      {/* Toggles */}
      <Toggle
        label="Semantic only"
        value={semanticOnly}
        onChange={onSemanticOnly}
      />
      <Toggle
        label="Show configs"
        value={showConfigs}
        onChange={onShowConfigs}
      />
      <Toggle
        label="Mock data"
        value={useMock}
        onChange={onUseMock}
        dimLabel
      />
    </header>
  );
}

function Toggle({
  label, value, onChange, dimLabel,
}: {
  label: string;
  value: boolean;
  onChange: (v: boolean) => void;
  dimLabel?: boolean;
}) {
  return (
    <button
      onClick={() => onChange(!value)}
      className={clsx(
        "flex items-center gap-1.5 text-xs rounded px-2 py-1 transition-colors",
        value
          ? "bg-indigo-600/20 text-indigo-300"
          : "text-slate-500 hover:text-slate-300"
      )}
    >
      {value
        ? <ToggleRight className="w-4 h-4" />
        : <ToggleLeft className="w-4 h-4" />}
      <span className={clsx(dimLabel && !value && "opacity-50")}>{label}</span>
    </button>
  );
}
