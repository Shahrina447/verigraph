# Fresh Verigraph Evaluation Report

## Scope

Follow-up benchmark rerun source state: `2fe416482917416a3097d9b83d4b42c54a081bff` (working tree at rerun time).

This report contains fresh rerun measurements from the current available repositories:

- Requests
- Django
- Excalidraw
- Redis
- Core (Home Assistant)

Linux was not evaluated because no Linux kernel checkout exists in the available workspaces.

The Verigraph executable was rebuilt with the `exact-tokens` feature. Fresh output databases were written outside the source repositories. Source repositories were not modified by the indexing or benchmark runs.

## 1. Master Indexing, Graph, and Efficiency Table

| Repository / Revision | Files Indexed | Files Skipped | Unsupported | Binary | Over Size | Parse | Flush | Resolution | Wall Time | Peak RSS | SQLite DB Size | Nodes | Edges | Calls Resolved / Total Call Refs | Calls Resolved % | Dropped | Builtins | Ambiguous | Unknown Receiver | External/Builtin Skipped | Imports / Inherits | Foreign-Key Check |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| Requests / `76dfda3dbbe33933fa68700320ad889a3b97aa6a` | 65 | 12 | 12 | 0 | 0 | 0.05 s | 0.02 s | 0.11 s | 0.21 s | 25.06 MiB | 2.55 MiB | 840 | 1,194 | 1,094 / 2,975 | 36.77% | 709 | 887 | 4 | 534 | 1,172 | 105 / 40 | PASS |
| Django / `bb4be85f88aa6535bcebf2cf2f7ea5661d8b45b5` | 4,325 | 17 | 15 | 2 | 0 | 0.93 s | 0.82 s | 11.35 s | 13.37 s | 310.87 MiB | 157.53 MiB | 46,855 | 64,449 | 57,867 / 216,755 | 26.70% | 86,918 | 31,140 | 2,307 | 73,984 | 71,970 | 8,770 / 5,916 | PASS |
| Excalidraw / `c2afe49b0c37eef1983e65fc6a4a15d873a1fd0c` | 1,108 | 5 | 5 | 0 | 0 | 0.44 s | 0.30 s | 6.62 s | 7.46 s | 167.83 MiB | 69.66 MiB | 12,132 | 27,780 | 40,664 / 108,245 | 37.57% | 64,217 | 0 | 4,792 | 27,412 | 5,789 | 3,722 / 17 | PASS |
| Redis / `a69622cf98a9dc4a18629b7603360e4e1cab0ed8` | 1,540 | 39 | 39 | 0 | 0 | 1.29 s | 0.34 s | 4.15 s | 5.87 s | 189.34 MiB | 60.33 MiB | 16,079 | 37,014 | 55,179 / 102,037 | 54.08% | 41,874 | 1,342 | 284 | 1,395 | 5,233 | 990 / 1 | PASS |
| Core / `30c66dda02a144c0c6223883d744ddaaa9aeebbe` | 29,232 | 30 | 30 | 0 | 0 | 6.07 s | 4.73 s | 46.68 s | 58.63 s | 1,085.14 MiB | 1,004.36 MiB | 206,021 | 445,135 | 307,843 / 945,049 | 32.57% | 421,326 | 217,536 | 21,127 | 356,841 | 283,601 | 108,873 / 14,759 | PASS |

The Requests call denominator is `resolved calls + dropped + external/builtin skipped = 2,975`.

The Django call denominator is `resolved calls + dropped + external/builtin skipped = 216,755`.

The Excalidraw call denominator is `resolved calls + dropped + external/builtin skipped = 108,245`.

The Redis call denominator is `resolved calls + dropped + external/builtin skipped = 102,037`.

The Core call denominator is `resolved calls + dropped + external/builtin skipped = 945,049`.

### Ignored files and skipped files

Verigraph distinguishes Git-ignored files from files it considers but records as skipped:

- **Git ignored:** files excluded by Git ignore rules or ignored by the repository's ignore configuration before candidate collection.
- **Unsupported:** a candidate file has an extension or name that Verigraph does not route to an AST parser, text Tier 2 parser, config Tier 3 parser, or handled manifest.
- **Binary:** a candidate file contains a null byte in the first 8 KiB.
- **Over size:** a candidate file is larger than 10 MiB.
- **Dropped:** a call reference was processed by the resolver but did not become a resolved internal edge.

The skipped-file audit found no `too_large`, `parse_error`, `encoding`, or `ignored` rows in these reruns. The exact ignored and skipped results were:

| Repository | Git-Ignored Files | Unsupported Files | Binary Files | Exact Unsupported/Binary Files |
|---|---:|---:|---:|---|
| Requests | 0 | 12 | 0 | `LICENSE`, `Makefile`, `NOTICE`, `docs/Makefile`, `docs/_themes/LICENSE`, `ext/LICENSE`, 6 certificate `Makefile`/fixture paths: `tests/certs/expired/Makefile`, `tests/certs/expired/ca/Makefile`, `tests/certs/expired/server/Makefile`, `tests/certs/mtls/Makefile`, `tests/certs/mtls/client/Makefile`, `tests/certs/valid/server/Makefile` |
| Django | 1 | 15 | 2 | `tests/.coveragerc` is Git ignored. Unsupported: `AUTHORS`, `INSTALL`, `LICENSE`, `django/contrib/gis/gdal/LICENSE`, `django/contrib/gis/geos/LICENSE`, `docs/Makefile`, `docs/spelling_wordlist`, `extras/django_bash_completion`, `tests/admin_scripts/custom_templates/project_template/additional_dir/Procfile`, `tests/forms_tests/field_tests/filepathfield_test_dir/README`, `tests/mail/attachments/file_txt`, `tests/staticfiles_tests/apps/test/static/test/CVS`, `tests/staticfiles_tests/project/documents/test/backup~`, `tests/user_commands/test_files/black`, `tests/view_tests/media/subdir/visible`. Binary: `tests/mail/attachments/file_png`, `tests/mail/attachments/file_png.txt`. |
| Excalidraw | 0 | 5 | 0 | `LICENSE`, `packages/laser-pointer/LICENSE`, `packages/math/LICENSE`, `packages/sloppy/LICENSE`, `public/_headers` |
| Redis | 3 | 39 | 0 | Git ignored: `deps/jemalloc/VERSION`, `deps/jemalloc/configure`, `tests/tmp/.gitignore`. The complete unsupported list is shown below. |
| Core | 1 | 30 | 0 | Git ignored: `.vscode/launch.json`. The complete unsupported list is shown below. |

Complete Redis unsupported paths:

```text
00-RELEASENOTES
BUGS
INSTALL
MANIFESTO
Makefile
deps/Makefile
deps/croaring/AUTHORS
deps/croaring/LICENSE
deps/croaring/Makefile
deps/fpconv/Makefile
deps/hdr_histogram/Makefile
deps/hiredis/COPYING
deps/hiredis/Makefile
deps/jemalloc/COPYING
deps/jemalloc/ChangeLog
deps/jemalloc/README
deps/linenoise/Makefile
deps/lua/COPYRIGHT
deps/lua/HISTORY
deps/lua/INSTALL
deps/lua/Makefile
deps/lua/README
deps/lua/etc/Makefile
deps/lua/etc/README
deps/lua/src/Makefile
deps/lua/test/README
deps/tre/LICENSE
deps/tre/Makefile
deps/xxhash/LICENSE
deps/xxhash/Makefile
modules/Makefile
modules/vector-sets/Makefile
modules/vector-sets/examples/glove-100/README
modules/vector-sets/examples/movies/README
src/Makefile
src/modules/Makefile
tests/modules/Makefile
utils/create-cluster/README
utils/lru/README
```

Complete Core unsupported paths:

```text
CODEOWNERS
homeassistant/backports/README
machine/generic-x86-64
machine/green
machine/khadas-vim3
machine/odroid-c2
machine/odroid-c4
machine/odroid-m1
machine/odroid-n2
machine/qemuarm-64
machine/qemux86-64
machine/raspberrypi3-64
machine/raspberrypi4-64
machine/raspberrypi5-64
machine/yellow
tests/components/august/fixtures/jwt
tests/components/august/fixtures/legacy_jwt
tests/components/august/fixtures/migration_jwt
tests/components/august/fixtures/reauth_jwt
tests/components/backup/fixtures/config_dir_contents/another_subdir/backups/not_backup
tests/components/backup/fixtures/config_dir_contents/backups/not_backup
tests/components/backup/fixtures/config_dir_contents/tmp_backups/not_backup
tests/components/homekit/fixtures/iids_v1
tests/components/homekit/fixtures/iids_v1_with_underscore
tests/components/homekit/fixtures/iids_v2
tests/components/homekit/fixtures/iids_v2_with_underscore
tests/components/husqvarna_automower/fixtures/jwt
tests/components/yale/fixtures/jwt
tests/components/yale/fixtures/reauth_jwt
tests/components/yale/fixtures/reauth_jwt_wrong_account
```

The Requests unsupported files are extensionless build/license files or certificates. The Django unsupported list includes license/text/build templates and fixture files. Redis unsupported files are mainly extensionless build manifests, Makefiles, notices, and README files. Core unsupported files are mainly extensionless machine-definition and fixture files.

The 12/17/5/39/30 unsupported counts are counts of files recorded in `skipped_files`; they are not parser crashes. Binary detection found 2 Django files only.

Tier 2 text files, Tier 3 configuration/document files, and handled manifests are **indexed**, not skipped:

- Tier 1 AST: `.py`, `.ts`, `.tsx`, `.js`, `.mjs`, `.cjs`, `.jsx`, `.rs`, `.c`, `.h`
- Tier 2 text: shell, Ruby, Go, Java, Kotlin, Swift, PHP, C#, C++, SQL, GraphQL, and protobuf extensions
- Tier 3 file/index: YAML, JSON, TOML, INI/CFG/CONF, environment, Markdown, text, Dockerfile, Makefile, XML, HTML, CSS/SCSS/LESS, and SVG
- Manifests: `Cargo.toml`, `pyproject.toml`, `package.json`, `Dockerfile`, and `requirements*.txt`

### Resolver drops by repository

| Repository | Dropped | External/Builtin Skipped | Builtins | Ambiguous | Unknown Receiver |
|---|---:|---:|---:|---:|---:|
| Requests | 709 | 1,172 | 887 | 4 | 534 |
| Django | 86,918 | 71,970 | 31,140 | 2,307 | 73,984 |
| Excalidraw | 64,217 | 5,789 | 0 | 4,792 | 27,412 |
| Redis | 41,874 | 5,233 | 1,342 | 284 | 1,395 |
| Core | 421,326 | 283,601 | 217,536 | 21,127 | 356,841 |

These counters describe unresolved or excluded call-resolution references:

- **Dropped:** the resolver's explicit unmatched/drop result.
- **External/builtin skipped:** external package and standard-library/builtin references excluded before internal resolution.
- **Builtins:** built-in names excluded from internal graph resolution.
- **Ambiguous:** more than one internal candidate matched the reference.
- **Unknown receiver:** the receiver or class context could not be determined.

## 2. Accuracy and Token-Savings Table

### B1 truth scoring

| Repository | Mode | B1 Precision | B1 Recall | B1 F1 | Call-Edge F1 | Import Recall | `IMPORTS_FROM` Recall | Naive Tokens | Sliced Tokens | Tokens Saved |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Requests | Pure Tree-Sitter | 95.7% | 87.8% | 91.6% | 92.5% | 80.1% | 90.0% | 16,814.8 average | 1,058.4 / 1,338.7 / 1,338.7 | 87.1% / 82.3% / 82.3% |
| Django | Pure Tree-Sitter | 89.9% | 80.4% | 84.9% | 80.4% | 78.1% | 85.9% | 55,413.4 average | 1,199.1 / 2,312.3 / 3,419.2 | 91.8% / 83.9% / 77.5% |
| Excalidraw | Pure Tree-Sitter | 75.1% | 73.3% | 74.2% | 60.3% | 81.1% | 88.5% | 319,508.6 average | 1,199.6 / 2,399.5 / 4,799.8 | 99.6% / 99.2% / 98.4% |
| Redis | Truth set not present in the benchmark suite | Not truth-derived | Not truth-derived | Not truth-derived | Not truth-derived | Not truth-derived | Not truth-derived | 1,422,366.7 average | 1,199.9 average | 99.9% |
| Core | Truth set not present in the benchmark suite | Not truth-derived | Not truth-derived | Not truth-derived | Not truth-derived | Not truth-derived | Not truth-derived | 24,255.0 for top node | 1,199.0 | 95.1% |

The token-savings columns for Requests, Django, and Excalidraw are ordered by 1,200 / 2,400 / 4,800 token caps.

### Slice node counts

| Repository | 1,200-Token Cap | 2,400-Token Cap | 4,800-Token Cap |
|---|---|---|---|
| Requests | 31.4 packed, 15.4 omitted; 70.7% average completeness | 46.8 packed, 0 omitted; 100.0% completeness | 46.8 packed, 0 omitted; 100.0% completeness |
| Django | 52.2 packed, 342.2 omitted; 20.9% average completeness | 161.6 packed, 232.8 omitted; 61.8% completeness | 266.2 packed, 128.2 omitted; 85.0% completeness |
| Excalidraw | 53.8 packed, 1,070.1 omitted; 5.2% average completeness | 128.2 packed, 995.7 omitted; 12.4% completeness | 355.2 packed, 768.7 omitted; 35.3% completeness |
| Redis | 21.1 packed, 1,562.3 omitted average at 1,200 tokens | 1,200-token-only sweep | 1,200-token-only sweep |
| Core | 40 packed, 41,000 omitted for the top sampled node at 1,200 tokens | 1,200-token-only sweep | 1,200-token-only sweep |

## 3. Post-Edit Verification

The 30-case benchmark used pinned temporary worktrees.

| Repository | Cases | TP | FN | FP | TN | Detection Recall | FPR | Exact Call-Site Hit | Median Latency | p95 Latency |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Requests | 8 break / 2 clean | 8 | 0 | 0 | 2 | 100.0% | 0.0% | 100.0% | 7.24 ms | 169.15 ms |
| Django | 8 break / 2 clean | 8 | 0 | 0 | 2 | 100.0% | 0.0% | 100.0% | 15.04 ms | 621.41 ms |
| Excalidraw | 8 break / 2 clean | 8 | 0 | 0 | 2 | 100.0% | 0.0% | 100.0% | 9.48 ms | 321.86 ms |
| Overall | 24 break / 6 clean | 24 | 0 | 0 | 6 | 100.0% | 0.0% | 100.0% | 9.77 ms | 368.55 ms |

### Breakage-class breakdown

| Breakage Class | Cases | TP | FN | Exact-Site Hits |
|---|---:|---:|---:|---:|
| Removed Callee | 6 | 6 | 0 | 6 |
| Renamed Export | 6 | 6 | 0 | 6 |
| Arity Mismatch | 6 | 6 | 0 | 6 |
| Broken Import | 6 | 6 | 0 | 6 |

## 4. Fresh Verigraph vs. Codebase-Memory-MCP

| Repository | Verigraph Wall | CBM Wall | CBM/Verigraph Wall Ratio | Verigraph DB | CBM DB | Verigraph Smaller | Verigraph Resolved Calls | CBM CALLS Edges | Verigraph B1 F1 | CBM B1 F1 | Verigraph Token Savings | CBM Token Savings |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---|
| Requests | 0.21 s | 4.81 s | 22.90× | 2.55 MiB | 9.63 MiB | 73.5% | 1,094 | 917 | 91.6% | Not rerun against a truth set | 87.1% | Not measured in the fresh CBM rerun |
| Django | 13.37 s | 23.75 s | 1.78× | 157.53 MiB | 273.17 MiB | 42.3% | 57,867 | 64,777 | 84.9% | Not rerun against a truth set | 91.8% | Not measured in the fresh CBM rerun |
| Excalidraw | 7.46 s | 11.01 s | 1.48× | 69.66 MiB | 102.67 MiB | 32.2% | 40,664 | 12,639 | 74.2% | Not rerun against a truth set | 99.6% | Not measured in the fresh CBM rerun |
| Redis | 5.87 s | 6.61 s | 1.13× | 60.33 MiB | 144.50 MiB | 58.3% | 55,179 | 40,527 | No truth set in the benchmark suite | Not rerun against a truth set | 99.9% | Not measured in the fresh CBM rerun |
| Core | 58.63 s | 33.85 s | 0.58× | 1,004.36 MiB | 2,109.50 MiB | 52.4% | 307,843 | 299,976 | No truth set in the benchmark suite | Not rerun against a truth set | 95.1% | Not measured in the fresh CBM rerun |

CBM caveats:

- Requests: 98 files indexed, 1 partial parse, 8 not-indexed files, 10 unresolved call candidates.
- Django: 5,491 files indexed, 41 partial parses, 9 unusable parses, 85 not-indexed files, 202 unresolved call candidates.
- Excalidraw: 1,129 files indexed, 69 partial parses, 1 unusable parse, 305 not-indexed files, 503 unresolved call candidates.
- Redis: 1,874 files indexed, 440 partial parses, 18 unusable parses, 5 not-indexed files, 622 unresolved call candidates.
- Core: 29,268 files indexed, 8 partial parses, 11 unusable parses, 36 not-indexed files, 6,829 unresolved call candidates.

## 5. Plain-English Glossary

- **Wall time:** Elapsed process time from index start through resolution. Lower is better.
- **Parse + flush:** Time spent parsing source and writing graph rows into SQLite. Lower is better.
- **Resolution:** Time spent resolving imports, calls, and inheritance. Lower is better.
- **Peak RSS:** Highest resident process memory. Lower is generally better.
- **SQLite DB size:** Size of the stored graph database. Smaller is better when coverage is comparable.
- **Nodes:** Graph objects including files, symbols, classes, functions, variables, modules, and fields.
- **Edges:** Stored relationships such as calls, imports, inheritance, usage, containment, and writes.
- **Files skipped:** Unsupported extensions or binary files that the Verigraph index deliberately did not parse. These are not parser crashes.
- **Dropped/unresolved references:** Call references that did not become resolved internal edges. Builtins, external packages, ambiguity, and unknown receivers are separate static-analysis categories.
- **Precision:** Correct predicted edges divided by all predicted edges. Higher is better.
- **Recall:** Correct predicted edges divided by all truth edges. Higher is better.
- **F1:** Harmonic mean of precision and recall. Higher is better.
- **Naive tokens:** Exact-token baseline from the full-file or neighbor source context.
- **Sliced tokens:** Tokens returned by the Verigraph slice.
- **Token savings:** `(naive - sliced) / naive × 100`. Higher is better.
- **TP:** A real breakage detected correctly.
- **FN:** A real breakage missed.
- **FP:** A clean edit falsely reported as broken.
- **TN:** A clean edit that passed.
- **Detection recall:** `TP / (TP + FN)`. Higher is better.
- **FPR:** `FP / (FP + TN)`. Lower is better.
- **Exact call-site hit:** The emitted diagnostic matched the seeded source file and line.
- **Median/p95 latency:** Median and tail verifier execution time. Lower is better.

## 6. Exact Source and Output Paths

Follow-up benchmark rerun source state: `2fe416482917416a3097d9b83d4b42c54a081bff`.

Follow-up rerun artifacts:

- `/tmp/verigraph-rerun-2fe4164/verification30.json`
- `/tmp/verigraph-rerun-2fe4164/verification30.log`
- `/tmp/verigraph-rerun-2fe4164/requests.edges.jsonl`
- `/tmp/verigraph-rerun-2fe4164/django.edges.jsonl`
- `/tmp/verigraph-rerun-2fe4164/excalidraw.edges.jsonl`
- `/tmp/verigraph-rerun-2fe4164/requests_b1.log`
- `/tmp/verigraph-rerun-2fe4164/django_b1.log`
- `/tmp/verigraph-rerun-2fe4164/excalidraw_b1.log`

### Fresh Verigraph databases

- `/tmp/verigraph-rerun-a79543c/requests.db`
- `/tmp/verigraph-rerun-a79543c/django.db`
- `/tmp/verigraph-rerun-a79543c/excalidraw.db`
- `/tmp/verigraph-rerun-a79543c/redis.db`
- `/tmp/verigraph-rerun-a79543c/core.db`

### Fresh timing and index logs

- `/tmp/verigraph-rerun-a79543c/requests.log`
- `/tmp/verigraph-rerun-a79543c/django.log`
- `/tmp/verigraph-rerun-a79543c/excalidraw.log`
- `/tmp/verigraph-rerun-a79543c/redis.log`
- `/tmp/verigraph-rerun-a79543c/core.log`
- `/tmp/verigraph-rerun-a79543c/requests.time`
- `/tmp/verigraph-rerun-a79543c/django.time`
- `/tmp/verigraph-rerun-a79543c/excalidraw.time`
- `/tmp/verigraph-rerun-a79543c/redis.time`
- `/tmp/verigraph-rerun-a79543c/core.time`

### Fresh B1 edge files and truth files

- `/tmp/verigraph-rerun-a79543c/requests.edges.jsonl`
- `/tmp/verigraph-rerun-a79543c/django.edges.jsonl`
- `/tmp/verigraph-rerun-a79543c/excalidraw.edges.jsonl`
- `/tmp/verigraph-rerun-a79543c/requests.edges.jsonl.metadata.json`
- `/tmp/verigraph-rerun-a79543c/django.edges.jsonl.metadata.json`
- `/tmp/verigraph-rerun-a79543c/excalidraw.edges.jsonl.metadata.json`
- `/home/abdullah/D_Drive/codegraph-bench-src/bench/truth/requests/edges.jsonl`
- `/home/abdullah/D_Drive/codegraph-bench-src/bench/truth/django/edges.jsonl`
- `/home/abdullah/D_Drive/codegraph-bench-src/bench/truth/excalidraw/edges.jsonl`

### Fresh token and verification artifacts

- `/tmp/verigraph-rerun-a79543c/budget_sweep.jsonl`
- `/tmp/verigraph-rerun-a79543c/token_savings_redis.csv`
- `/tmp/verigraph-rerun-a79543c/token_savings_redis.log`
- `/tmp/verigraph-rerun-a79543c/token_savings_core.csv`
- `/tmp/verigraph-rerun-a79543c/token_savings_core.log`
- `/tmp/verigraph-rerun-a79543c/verification30.json`
- `/tmp/verigraph-rerun-a79543c/verification30.log`
- `/tmp/verigraph_linux_eval_pinned/requests.db`
- `/tmp/verigraph_linux_eval_pinned/django.db`
- `/tmp/verigraph_linux_eval_pinned/excalidraw.db`

### Fresh CBM rerun artifacts

- `/tmp/verigraph-rerun-a79543c/cbm/requests.json`
- `/tmp/verigraph-rerun-a79543c/cbm/django.json`
- `/tmp/verigraph-rerun-a79543c/cbm/excalidraw.json`
- `/tmp/verigraph-rerun-a79543c/cbm/redis.json`
- `/tmp/verigraph-rerun-a79543c/cbm/core.json`
- `/tmp/verigraph-rerun-a79543c/cbm/requests.time`
- `/tmp/verigraph-rerun-a79543c/cbm/django.time`
- `/tmp/verigraph-rerun-a79543c/cbm/excalidraw.time`
- `/tmp/verigraph-rerun-a79543c/cbm/redis.time`
- `/tmp/verigraph-rerun-a79543c/cbm/core.time`
- `/home/abdullah/.cache/codebase-memory-mcp/home-abdullah-D_Drive-requests.db`
- `/home/abdullah/.cache/codebase-memory-mcp/home-abdullah-D_Drive-django.db`
- `/home/abdullah/.cache/codebase-memory-mcp/home-abdullah-D_Drive-excalidraw.db`
- `/home/abdullah/.cache/codebase-memory-mcp/home-abdullah-D_Drive-redis.db`
- `/home/abdullah/.cache/codebase-memory-mcp/home-abdullah-D_Drive-core.db`
