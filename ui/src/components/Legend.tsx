import { NODE_COLOR, EDGE_COLOR } from "@/lib/colors";
import type { NodeKind, SourceTier } from "@/types/graph";

const nodeKinds: { kind: NodeKind; label: string }[] = [
  { kind: "func",   label: "Function" },
  { kind: "class",  label: "Class" },
  { kind: "file",   label: "File" },
  { kind: "config", label: "Config" },
];

const edgeTiers: { tier: SourceTier; label: string; dash?: boolean }[] = [
  { tier: "ast_scope", label: "AST scope" },
  { tier: "scip",      label: "SCIP fallback", dash: true },
  { tier: "meta",      label: "Config ref",    dash: true },
];

export default function Legend() {
  return (
    <div className="absolute bottom-4 left-4 bg-[#1a1d27]/90 backdrop-blur border border-[#2a2d3a] rounded-lg p-3 text-xs space-y-3 pointer-events-none">
      {/* Nodes */}
      <div>
        <p className="text-slate-400 font-medium mb-1.5">Node kind</p>
        <div className="space-y-1">
          {nodeKinds.map(({ kind, label }) => (
            <div key={kind} className="flex items-center gap-2">
              <span
                className="w-3 h-3 rounded-full inline-block"
                style={{ background: NODE_COLOR[kind] }}
              />
              <span className="text-slate-300">{label}</span>
            </div>
          ))}
        </div>
      </div>

      {/* Edges */}
      <div>
        <p className="text-slate-400 font-medium mb-1.5">Edge tier</p>
        <div className="space-y-1">
          {edgeTiers.map(({ tier, label, dash }) => (
            <div key={tier} className="flex items-center gap-2">
              <span className="w-6 h-0.5 inline-block" style={{
                background: EDGE_COLOR[tier],
                borderTop: dash ? `2px dashed ${EDGE_COLOR[tier]}` : undefined,
                height: dash ? 0 : undefined,
              }} />
              <span className="text-slate-300">{label}</span>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
