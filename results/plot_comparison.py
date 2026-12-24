#!/usr/bin/env python3
"""Generate publication-style multi-panel benchmark comparison chart for verigraph."""
from pathlib import Path
from matplotlib.patches import Patch
import matplotlib.pyplot as plt
import numpy as np
import pandas as pd

RESULTS_DIR = Path(__file__).resolve().parent
COMP_CSV = RESULTS_DIR / "verigraph_comparison.csv"
TOKENS_CSV = RESULTS_DIR / "verigraph_tokens.csv"
OUT_PNG = RESULTS_DIR / "verigraph_benchmark_chart.png"

TOOL_COLORS = {
    "verigraph": "#10B981",
    "PipesHub": "#3B82F6",
    "Graphify": "#F59E0B",
    "codebase-memory-mcp": "#8B5CF6",
    "CodeGraphContext": "#94A3B8",
}

LATENCY_COLORS = {
    "Latency p50": "#10B981",
    "Latency p95": "#059669",
    "Latency p99": "#065F46",
}


def add_bar_labels(ax, rects, fmt="{:.1f}", fontsize=7.5, y_offset=1.5):
    for rect in rects:
        h = rect.get_height()
        if np.isnan(h):
            continue
        ax.annotate(
            fmt.format(h),
            xy=(rect.get_x() + rect.get_width() / 2.0, h),
            xytext=(0, y_offset),
            textcoords="offset points",
            ha="center",
            va="bottom",
            fontsize=fontsize,
            fontweight="semibold",
            color="#1E293B",
        )


def style_axes(ax, title, ylabel, ylim):
    ax.set_title(title, fontsize=11.5, fontweight="bold", pad=12, color="#0F172A")
    ax.set_ylabel(ylabel, fontsize=10, color="#334155")
    ax.set_ylim(*ylim)
    ax.yaxis.grid(True, linestyle="--", linewidth=0.7, alpha=0.4, color="#94A3B8")
    ax.set_axisbelow(True)
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.spines["left"].set_color("#CBD5E1")
    ax.spines["bottom"].set_color("#CBD5E1")
    ax.tick_params(colors="#334155", labelsize=9)


def main():
    df = pd.read_csv(COMP_CSV)
    tok_df = pd.read_csv(TOKENS_CSV)

    plt.rcParams.update({
        "font.family": "sans-serif",
        "font.sans-serif": ["DejaVu Sans", "Arial", "Helvetica"],
        "axes.facecolor": "#FFFFFF",
        "figure.facecolor": "#FFFFFF",
    })

    fig, (ax1, ax2, ax3) = plt.subplots(1, 3, figsize=(22, 7.0), dpi=300)
    fig.subplots_adjust(top=0.80, bottom=0.17, left=0.05, right=0.96, wspace=0.26)

    tools = df["Tool"].tolist()
    n_tools = len(tools)

    # ------------------------------------------------------------------
    # Panel A: B1 Accuracy (F1 %) across requests, django, excalidraw, redis
    # ------------------------------------------------------------------
    b1_cols = [
        ("Requests_Py_F1", "requests\n(Py)"),
        ("Django_Py_F1", "django\n(Py)"),
        ("Excalidraw_TS_F1", "excalidraw\n(TS)"),
        ("Redis_C_F1", "redis\n(C)"),
    ]
    x_a = np.arange(len(b1_cols))
    width_a = 0.155

    for idx, tool in enumerate(tools):
        row = df.loc[df["Tool"] == tool].iloc[0]
        vals = [pd.to_numeric(row[c], errors="coerce") for c, _ in b1_cols]
        offset = (idx - (n_tools - 1) / 2.0) * width_a
        plot_vals = [0.0 if np.isnan(v) else v for v in vals]
        bars = ax1.bar(
            x_a + offset,
            plot_vals,
            width=width_a * 0.92,
            label=tool,
            color=TOOL_COLORS[tool],
            edgecolor="white",
            linewidth=0.6,
        )
        # Hide zero-height placeholder bars for N/A entries before labeling
        for rect, raw_v in zip(bars, vals):
            if np.isnan(raw_v):
                rect.set_visible(False)
                rect.set_height(np.nan)
        add_bar_labels(ax1, bars, fmt="{:.1f}", fontsize=6.4, y_offset=2)

    ax1.set_xticks(x_a)
    ax1.set_xticklabels([lbl for _, lbl in b1_cols])
    style_axes(ax1, "A. B1 Graph Accuracy (F1 %)", "F1 Score (%)", (0, 122))
    tool_handles = [
        Patch(facecolor=TOOL_COLORS[t], edgecolor="white", label=t) for t in tools
    ]
    ax1.legend(
        handles=tool_handles,
        frameon=True,
        facecolor="#F8FAFC",
        edgecolor="#E2E8F0",
        fontsize=7.8,
        loc="upper center",
        ncol=3,
    )

    # ------------------------------------------------------------------
    # Panel B: Token Reduction (%) & Incremental Sync F1 (%)
    # ------------------------------------------------------------------
    b_cols = [
        ("Token_Reduction_Pct", "Token Reduction\n(%)"),
        ("Incremental_Sync_F1", "Incremental Sync\nF1 (%)"),
    ]
    x_b = np.arange(len(b_cols))
    width_b = 0.155

    for idx, tool in enumerate(tools):
        row = df.loc[df["Tool"] == tool].iloc[0]
        vals = [pd.to_numeric(row[c], errors="coerce") for c, _ in b_cols]
        offset = (idx - (n_tools - 1) / 2.0) * width_b
        plot_vals = [0.0 if np.isnan(v) else v for v in vals]
        bars = ax2.bar(
            x_b + offset,
            plot_vals,
            width=width_b * 0.92,
            label=tool,
            color=TOOL_COLORS[tool],
            edgecolor="white",
            linewidth=0.6,
        )
        for rect, raw_v in zip(bars, vals):
            if np.isnan(raw_v):
                rect.set_visible(False)
                rect.set_height(np.nan)
        add_bar_labels(ax2, bars, fmt="{:.1f}%", fontsize=7.0, y_offset=2)

    ax2.set_xticks(x_b)
    ax2.set_xticklabels([lbl for _, lbl in b_cols])
    style_axes(ax2, "B. Token Reduction & Incremental Sync", "Percentage (%)", (0, 122))
    ax2.legend(
        handles=tool_handles,
        frameon=True,
        facecolor="#F8FAFC",
        edgecolor="#E2E8F0",
        fontsize=7.8,
        loc="upper center",
        ncol=3,
    )

    # ------------------------------------------------------------------
    # Panel C: verigraph Tool Latency (ms) + Fault-Injection Detection (%)
    # ------------------------------------------------------------------
    lat_tools = ["search_symbol", "slice_context", "verify_file"]
    lat_metrics = ["Latency p50", "Latency p95", "Latency p99"]
    x_c = np.arange(len(lat_tools))
    width_c = 0.23

    for idx, metric in enumerate(lat_metrics):
        vals = []
        for t in lat_tools:
            sub = tok_df[(tok_df["Metric"] == metric) & (tok_df["Category"] == t)]
            vals.append(float(sub["Value"].iloc[0]))
        offset = (idx - 1) * width_c
        bars = ax3.bar(
            x_c + offset,
            vals,
            width=width_c * 0.92,
            label=metric.replace("Latency ", ""),
            color=LATENCY_COLORS[metric],
            edgecolor="white",
            linewidth=0.6,
        )
        add_bar_labels(ax3, bars, fmt="{:.1f}", fontsize=7.5, y_offset=2)

    # Right-side twin axis for Fault-Injection Detection vs False Alarms
    ax3_r = ax3.twinx()
    fault_det = float(
        tok_df[(tok_df["Metric"] == "Fault Injection") & (tok_df["Category"] == "Detection Rate")]["Value"].iloc[0]
    )
    fault_fa = float(
        tok_df[(tok_df["Metric"] == "Fault Injection") & (tok_df["Category"] == "False Alarm Rate")]["Value"].iloc[0]
    )

    x_fault = np.array([3.15, 3.75])
    fault_bars = ax3_r.bar(
        x_fault,
        [fault_det, fault_fa],
        width=0.42,
        color=["#10B981", "#EF4444"],
        edgecolor="white",
        linewidth=0.6,
        alpha=0.9,
    )
    for rect, val in zip(fault_bars, [fault_det, fault_fa]):
        ax3_r.annotate(
            f"{val:.0f}%",
            xy=(rect.get_x() + rect.get_width() / 2.0, val),
            xytext=(0, 3),
            textcoords="offset points",
            ha="center",
            va="bottom",
            fontsize=8.0,
            fontweight="bold",
            color="#0F172A",
        )

    ax3.axvline(2.58, color="#CBD5E1", linestyle=":", linewidth=1.2)
    ax3.set_xticks([0, 1, 2, 3.15, 3.75])
    ax3.set_xticklabels(
        ["search\nsymbol", "slice\ncontext", "verify\nfile", "Fault\nDetect", "False\nAlarm"],
        fontsize=8.5,
    )
    style_axes(ax3, "C. verigraph Latency & Fault Detection", "Latency (ms)", (0, 21))
    ax3_r.set_ylabel("Fault Rate (%)", fontsize=10, color="#334155")
    ax3_r.set_ylim(0, 118)
    ax3_r.spines["top"].set_visible(False)
    ax3_r.spines["left"].set_visible(False)
    ax3_r.spines["right"].set_color("#CBD5E1")
    ax3_r.tick_params(colors="#334155", labelsize=9)
    ax3.legend(
        title="Latency",
        title_fontsize=8,
        frameon=True,
        facecolor="#F8FAFC",
        edgecolor="#E2E8F0",
        fontsize=8,
        loc="upper left",
    )

    fig.suptitle(
        "Verigraph Code-Graph MCP Benchmark Comparison",
        fontsize=15,
        fontweight="bold",
        color="#0F172A",
        y=0.95,
    )
    fig.text(
        0.5,
        0.03,
        "Note: redis (C) uses verigraph's scip-clang extension. Cold_Index_Time_s in verigraph_comparison.csv reflects redis (902 files, 4.12 s) for verigraph vs. home-assistant (29,195 files) for competing tools.",
        ha="center",
        va="center",
        fontsize=8.5,
        color="#475569",
        style="italic",
    )

    fig.savefig(OUT_PNG, dpi=300)
    print(f"Saved {OUT_PNG}")


if __name__ == "__main__":
    main()
