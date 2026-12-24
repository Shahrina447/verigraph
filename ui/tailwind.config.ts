import type { Config } from "tailwindcss";

const config: Config = {
  content: ["./src/**/*.{ts,tsx}"],
  theme: {
    extend: {
      colors: {
        bg:      "#0f1117",
        surface: "#1a1d27",
        border:  "#2a2d3a",
        accent:  "#6366f1",
        muted:   "#64748b",
        // node kind palette
        "node-file":   "#64748b",
        "node-class":  "#f59e0b",
        "node-func":   "#22d3ee",
        "node-config": "#34d399",
        // edge tier palette
        "edge-ast":  "#6366f1",
        "edge-scip": "#f472b6",
        "edge-meta": "#34d399",
      },
    },
  },
  plugins: [],
};

export default config;
