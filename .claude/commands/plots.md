---
description: Regenerate all figures and summary tables from raw results
argument-hint: [results-dir]
---
Run `uv run --project analysis analysis/plots.py ${ARGUMENTS:-results}`. It reads only raw JSONL and manifests and writes to analysis/out/. List the generated figures and print the summary table (mean and 95% bootstrap CI per cell).
