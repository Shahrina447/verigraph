"use client";
import { useState, useEffect } from "react";
import type { GraphData } from "@/types/graph";
import { MOCK_GRAPH } from "@/lib/mock";

export function useGraphData(apiBase: string, useMock: boolean) {
  const [data, setData] = useState<GraphData | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (useMock) {
      setData(MOCK_GRAPH);
      setLoading(false);
      return;
    }
    setLoading(true);
    fetch(`${apiBase}/graph`)
      .then((r) => {
        if (!r.ok) throw new Error(`${r.status} ${r.statusText}`);
        return r.json() as Promise<GraphData>;
      })
      .then((d) => { setData(d); setLoading(false); })
      .catch((e: Error) => { setError(e.message); setLoading(false); });
  }, [apiBase, useMock]);

  return { data, loading, error };
}
