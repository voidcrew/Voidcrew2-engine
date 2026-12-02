# Performance: measured work and faithful optimization routes

## Long-round memory fixes (2026-12-01)

Icon mutation now releases private pixel results after committing them to the
original icon slot. Public icon identities and aliases remain stable; bytecodes
that expose a separate result retain it. An offline 10,000-mutation regression
keeps two icon slots and 128 pixel bytes instead of appending one slot per mutation.

Immutable resource decodes have a 64 MiB LRU retention budget, configurable with
`RUSTYOND_ICON_CACHE_MIB`; `0` disables strong cache retention. Recency updates and
victim selection use linked resource IDs rather than repeated full-map scans.
Weak entries reuse bases still owned by live icon values after eviction, avoiding
duplicate decoding while another owner keeps the pixels alive. Dead weak entries
are periodically pruned. The budget counts estimated decoded allocations; hash
table and allocator overhead are additional. Live icon values own memory outside
this budget. Compressed resources and client resource ordinals are preserved.

Reclaimed object/list IDs now leave the filter metadata caches. Live detached
filter proxies keep their existing status. Retired animation pruning reuses its
allocation. Gated zero-candidate draining clears the plain-value queue in one
operation, preserving counts, deferrals and diagnostic totals.

`RUSTYOND_MEM_LOG` samples once per world initially and then at 15-second intervals.
The existing text line is followed by `[mem-detail]` JSON: live/dead object counts,
reserved object/list storage, assoc entry/header counts, string buffers, distinct
pixel allocations, decoded-cache usage, filter metadata and refcount queues,
plus RSS/private bytes. Shared pixel allocations are counted once; decoded bases
held only by the cache are included. These counters are not a complete heap
profiler: B-tree node/allocator overhead and file-backed mapping classification
are not fully accounted for.
Freed payloads may also remain in allocator-reserved pages, so lower live byte
counts need not immediately lower RSS. Filter-cache entry counts are ordered as
owners, detached proxies, attached-list classifications and negative classifications.

For lifecycle comparisons, set `RUSTYOND_MEM_REQUEST` to a request path before
launch. The benchmark's `mem_req_path` works directly. Each changed complete JSON
value sampled at a tick boundary produces a labeled census without the periodic
timer. Unset it to skip file polling. The `stores` object breaks out dense field
buffers, list header/payload and association storage, zero-stored-count candidates,
string buffers and indexes, immutable appearances, RSC mappings, map cells,
positions, contents, network journal, scene and parked scheduler frames.
Object table bytes already include inline fields. Decoded-cache bytes overlap
unique pixels. Mapped length is virtual file extent. Hash tables use reported
capacity times entry size, trees use occupied payload only, and scheduler bytes
omit index nodes. RSS and private bytes come from the OS. A zero stored count can
still have native or temporary roots. Measure private bytes and RSS independently
and compare equivalent points in each cycle.

Remaining lifetime work: returned icon values, interned dynamic text and stable
dynamic resources still require root-aware reclamation. Large-world zero-count
reclamation remains gated by `RUSTYOND_REFCOUNT_COLLAPSE`; the diagnostics report
that gate separately from the proc-exit threshold. Infinite-animation retirement
still needs its exact replacement/cancellation ownership rules; no arbitrary
timeout or global ID reuse was introduced.

Release verification can use `tests/probes_diff/run_diff.ps1 -OfflineOracle`.
It requires a matching native cache and fails before launching DreamDaemon when
the cache is missing or stale. It does not generate new oracle evidence.

## Earlier measurements

Status: 2026-11-25. The allocator/profiler changes here were first measured in
the separate `RustDream-playground` copy (same source at the time) against real
Voidcrew and the existing perf fixtures. The real tree was not used as a lab.

## Measured results

Workload: `G:/Voidcrew-mothgen/tgstation.dmb`, `--until-mc 300 --serve 26 --quiet`,
release builds, no profiler/capture flags. Same tick count and the same three
pre-existing runtime errors in every run.

| Build | Wall | Peak private |
|---|---:|---:|
| stock release | 26.3 s | 1,324 MiB |
| + mimalloc | 23.6 s | 1,361 MiB |
| + mimalloc + PGO | 21.7 s | 1,364 MiB |

Microbenchmarks (median ms; stock release -> mimalloc -> PGO): mapscale
128x128 heap 1310 -> 1070 -> 946, view 122 -> 84.7 -> 80.7; methodlookup
428 -> 319 -> 216; fieldwalk 117 -> 95.2 -> 81.6; listcorners
549 -> 544 -> 265; listsubtract 56.0 -> 55.2 -> 46.9.

## Implemented in the real tree (2026-11-25)

Four of the faithful routes below are now implemented and validated:

1. **Decoded-icon cache.** `/icon/New` from an immutable resource id reuses one
   decoded base `Rc<Icon>`; every mutating icon proc still copies on write, and
   file/text paths are not cached. `/icon/New` self time fell from 4.88 s to
   ~0.56 s on the 300-tick run; the first step took the run from 23.6 s to
   15.8 s. Memory rose by about 200 MiB (1.36 GiB -> 1.57 GiB private).
2. **`refcount()` / `HandleQueue`.** Snapshot counts are now an id-indexed
   `Vec<u32>` instead of a hashed map, the heap walk counts and queues
   references in one pass without a per-node `held` vector, and `Cut` has a
   no-associations fast path. The exact-count/reuse policy is unchanged.
   `HandleQueue` self time fell from 2.76 s to ~1.9 s.
3. **Type-descendant index.** `typesof()` caches the class ids under a queried
   root in `type_order`; each call still builds a fresh DM list. Combined with
   the assoc-only insert path, `typecacheof` self time fell from ~0.53 s to
   ~0.26 s.
4. **Assoc-only `/list` insert.** Lists whose vector is exactly their assoc keys
   skip the linear membership scan for a new key. Every direct `dmlists`
   mutator marks the list dirty, and the fast path also checks vector and assoc
   lengths. All list/alist/typecache probes pass.

Final 300-tick Voidcrew run: **15.4 s wall, 1,567 MiB private, 300 ticks and
the same three pre-existing runtime errors**. Differential suite: **2475
checks, 2418 PASS, 0 FAIL, 57 N/A**. `cargo test --release`: 257 passed. The
parallel suite occasionally flakes in `byondapi` (a threaded probe); isolated
runs are 45/45.

Remaining work: `master/Initialize` and `early_assets/Initialize` still account
for most measured action time, and `refcount()` remains ~1.8 s of the 300-tick
run. The next faithful gains need generic call/field/list work, not game-specific
shortcuts. The decoded-icon cache is now bounded as described above; cache
retention and the lifetime of returned icon values are separate concerns.

Decisions:

- **mimalloc: adopted.** Small, allocation-only change; no DM semantics.
- **PGO: optional release pipeline.** Workload/machine-specific; train with a
  standard boot/serve plus fixtures, regenerate after large changes, never commit
  the profile data. It is codegen-only.
- **Fat LTO + codegen-units=1: not adopted.** It was neutral or slower on these
  workloads (mapscale heap 1.17 -> 1.43 s in one run).
- **Thin LTO: not adopted.** Within noise.
- **`target-cpu=native`: local experiments only.** Neutral except ~5% on
  methodlookup; not portable.
- **Allocation/hot-path redesign: in progress.** Four routes above are
  implemented; the remaining candidates are below.

## Profiler

`RUSTYOND_PROFILE` (per-proc inclusive/self and per-opcode timer) now:

- dumps at the end of headless runs, including MC-timeout runs;
- prints totals and percentages instead of only raw microseconds;
- has `[proaction]`, the root scheduler action each nested proc rolls up into;
- has `RUSTYOND_PROFILE_PROCS` (proc/action only, lower overhead) and
  `RUSTYOND_PROFILE_OPS` (opt into the per-opcode timer).

The sampled capture profiler (`RUSTYOND_CAPTURE_FLAG`, live serve) remains the
lower-overhead view; use the per-call timer for rankings, not literal CPU shares.

Representative 300-tick profile (proc-only mode; wall 21.7 s, self total 17.0 s):

| Proc | self | share |
|---|---:|---:|
| `/icon/New` | 4.88 s | 28.6% |
| `garbage/HandleQueue` | 2.76 s | 16.2% |
| `master/Initialize` | 2.33 s | 13.7% |
| `greyscale/GetColoredIconByType` | 0.53 s | 3.1% |
| `typecacheof` | 0.53 s | 3.1% |

Top actions: `early_assets/Initialize` 6.65 s (39%), `master/Initialize` 3.88 s
(22.7%), `master/Loop` 2.76 s (16.2%), `greyscale/Initialize` 1.92 s (11.3%).

## Faithful optimization routes

These are checkable against the engine in `../byond-re`; none relies on skipping
game work, changing scheduling, or game-specific fast paths.

### 1. `/icon/New` decoded-icon cache

Engine: icon values are mutable; the engine's decoded icon/resource contexts are
copied or moved rather than shared as mutable DM values. The runtime already
represents icon pixels with `Rc<Icon>` and copies on mutation (`Rc::make_mut`).

Route: cache the **immutable decoded base Icon** by exact resource bytes (not by
file name alone), return a shared `Rc` to it, and let any mutation copy-on-write.
Selection (`icon(file, state, dir, frame, moving)`) either caches per parameter
tuple or reuses the cached base and builds the selected copy. Invalidate by
content; never cache a mutated icon or a mutable DM list.

Validation: `icon`, `iconproc`, `iconops`, `iconblend`, `iconstates`, greyscale
probes, plus explicit mutation/selection tests; bounded cache memory.

### 2. `garbage/HandleQueue`

Engine: `refcount()` is an exact current count (the byondapi call computes it and
excludes the temporary reference); `List_Cut` is a native list operation with
plain-list semantics. The runtime's refcount snapshot cache is documented as a
correctness approximation, so do not make it staler.

Route: treat this as generic list/refcount work. Optimize `Lists::cut` for plain
lists (avoid collecting removed values when no associations need cleanup),
list index reads, and exact reference counting. Do not special-case
`HandleQueue`, skip queue entries, or change qdel/GC ordering.

Validation: list and lifecycle probes, `refcount`/qdel order, and a served round
with the queue populated; profile native callees rather than guessing.

### 3. `master/Initialize` / `early_assets/Initialize`

Engine: the DMB loader builds the type tree once at load (`LoadDMB_BuildTypeTree`),
and `typesof`/subtypes work from that hierarchy. There is no engine shortcut for
subsystem initialization.

Route: runtime-general work only — cache immutable descendant class-id vectors
from the class parent table in the existing type order, use them to build fresh
`typesof`/`subtypesof` result lists, and reduce repeated field/list access.
Never cache a mutable returned DM list; class sets are fixed for a DMB.

Validation: `typesof`/subtypes probes and existing boot/round tests; ordering
must match dd.exe.

### 4. `typecacheof`

The returned list is mutable and visible to DM, so it must not be cached.

Route: optimize what it calls — the type descendant index above, and the
associative-list insert path in `Lists::set`. For a `/list`, a new non-positional
key joins the item vector only when no item is the same value; the current
implementation scans the item vector for every new key. An internal membership
index can make this O(1)-ish while preserving duplicates, positional order and
assoc values.

Validation: list model/alist/list-corner probes; `typecacheof` is just one user
of the general list behavior.

### 5. Greyscale initialization

DM code, no engine fast path. The cost is icon decode/selection plus list/type
work underneath. Route: the decoded-icon cache and generic list/type index
changes above; do not cache greyscale configuration results in the runtime.

Validation: existing icon/greyscale probes and a served round with greyscale
previews; no visual or wire differences.

## Not faithful

Caching mutable DM results, skipping game subsystem work, stale refcounts,
approximate pathfinding/view order, parallelizing VM execution, game-specific
queue shortcuts, and fast-math/FP reassociation.

## Large-world garbage collection

The default `RUSTYOND_LARGE_GC=on` processes zero-reference values in scheduler slices after 200,000 combined object and list IDs. Use `off` for the legacy large-world policy. Use `guard` for verification. Its reverse walk checks direct roots and reads incoming edges independently from physical storage. A candidate with a possible incoming edge requires a full forward mark from the roots. Each pass can share the resulting marks between automatic releases until DM runs again. Underflow and reachability violations terminate a guarded run. Explicit parent deletion uses the normal destruction path and can invalidate aliases.

For differential tests set `RUSTYOND_TEST_GC_THRESHOLD=0` together with `RUSTYOND_LARGE_GC=guard`. The default threshold is appropriate for workload measurements.

Three independently restarted Voidcrew lava benchmarks per mode measured the following medians. Startup ends at completed Master initialization and pregame. Each load and teardown figure is the median of the three process medians. Idle tick usage comes from 100 pregame ticks per process at 20 FPS.

| Mode | Startup (s) | Lava load (s) | Teardown (s) | Mean idle tick wall (ms) | Idle tick budget used |
| --- | ---: | ---: | ---: | ---: | ---: |
| `off` | 32.42 | 14.52 | 10.88 | 49.43 | 1.20% |
| `on` | 31.53 | 13.72 | 10.74 | 49.49 | 1.24% |
| `guard` | 31.74 | 14.75 | 11.79 | 49.48 | 1.64% |

Guarded process-median load times ranged from 14.25 to 16.94 s. The first lava load created a reusable turf plane and retained 94.9–122.0 MiB RSS after teardown. Later guarded cycles retained 31.6–52.3 MiB. The separate six-minute guarded playing idle grew 16.3 MiB and the game recorded zero hard deletes.
