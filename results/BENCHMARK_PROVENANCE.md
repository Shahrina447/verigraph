# Benchmark Provenance

This note separates saved evidence from results that should be treated as current reruns.

## Current rerun

- Source state for the 30-case and three-repository B1 rerun described in `fresh_evaluation_report.md`: `2fe416482917416a3097d9b83d4b42c54a081bff`.
- Requests B1 rerun: 91.6% overall F1.
- Django B1 rerun: 84.9% overall F1.
- Excalidraw B1 rerun: 74.2% overall F1.
- Verification rerun: 24/24 breakages detected, 6/6 clean controls passed.

The exact rerun logs and JSONs are listed in `fresh_evaluation_report.md`; some are in `/tmp` and must be copied into persistent storage before publication.

## Saved mixed runs

`bench_summary.csv` is a saved artifact containing older and mixed runs. It should not be presented as a single reproducible rerun of one source revision. It remains useful for historical comparison and for extracting the stored confidence-tier totals.

`verigraph_comparison.csv` mixes summary metrics and historical tools. Until every row has a pinned source, binary, database, truth set, and rerun date, use it only as a summary and label it as mixed provenance.

## Confidence calibration

`confidence_calibration.csv` contains the exact confidence-tier totals and stored precision values extracted from `bench_summary.csv`.

Important interpretation:

- Django 0.90 precision is 19.491525423728813%, not a high-trust 90% tier.
- Django 0.80 precision is 65.86826347305389%.
- Excalidraw 0.95 precision is 78.64530399952173%.
- Requests 0.80 precision is 100.0% but the tier contains only one prediction.

These values are not recalibration estimates; they are measurements in the saved artifact.

## Redis and Core

No saved Redis or Core B1 truth rerun is sufficient for a publication-grade Redis/Core B1 table.

Redis/Core token and indexing artifacts may be reported separately, but they must not be labeled with unavailable B1 values.
