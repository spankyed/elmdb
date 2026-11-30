# elmdb v2 — Scale & Churn Performance Baseline (Phase 1)

Measured via `cargo xtask bench-scale --scale full` (`crates/elmdb/examples/bench_scale.rs`, `--release`) on macOS (Apple Silicon) against the Phase 1 baseline before Phases 2–4 algorithmic optimizations.

## Phase 1 Baseline Measurements

### 1. Relational / Filter Scale (`100,000` rows)
- Bulk load: `609.7 ms` | `data.mdb = 44.48 MiB` | `RSS = 66.8 MiB`

| Workload | Phase 1 p50 | Phase 1 p95 | Phase 1 p99 | Notes |
|---|---:|---:|---:|---|
| `eq_selectivity_0.01pct_ids` | 2.9 us | 5.5 us | 6.1 us | `rows=8` |
| `eq_selectivity_1pct_ids` | 17.9 us | 19.0 us | 21.8 us | `rows=986` |
| `eq_selectivity_10pct_ids` | 95.4 us | 99.6 us | 117.1 us | `rows=10,024` |
| `eq_selectivity_50pct_ids` | 405.2 us | 422.3 us | 461.2 us | `rows=49,708` |
| `compound_eq2_range_order_desc_limit20` | 6,215.2 us | 6,711.9 us | 6,735.3 us | `rows=20` (Phase 2 compound + order pushdown target) |
| `projected_1field_1pct_rows` | 442.2 us | 749.6 us | 770.8 us | `rows=986` (Phase 2 covering-index target) |
| `exists_50pct_early_stop` | 84.3 us | 87.4 us | 90.6 us | `exists=true` (Phase 2 pipelined `BatchStream` target) |

### 2. Vector Scale & Churn (`20,000 x 384d` clustered embeddings)
- Load + index: `190.3 s` | `data.mdb = 77.36 MiB` | `RSS = 93.9 MiB`

| Workload | Phase 1 p50 | Phase 1 p95 | Phase 1 p99 | Recall@10 |
|---|---:|---:|---:|---|
| `vec_fresh_sel_0.5pct` | 142.1 us | 146.7 us | 153.4 us | 100.0% |
| `vec_fresh_sel_2pct` | 509.8 us | 514.3 us | 521.4 us | 100.0% |
| `vec_fresh_sel_5pct` | 1,238.9 us | 1,312.4 us | 1,372.4 us | 100.0% |
| `vec_fresh_sel_10pct` | 2,991.9 us | 3,612.6 us | 3,631.3 us | 100.0% |
| `vec_fresh_sel_50pct` | 1,737.3 us | 1,820.2 us | 1,880.7 us | 100.0% |
| `vec_post_churn_sel_0.5pct` | 99.0 us | 101.2 us | 105.0 us | 100.0% |
| `vec_post_churn_sel_2pct` | 386.0 us | 394.2 us | 403.2 us | 100.0% |
| `vec_post_churn_sel_5pct` | 891.8 us | 901.0 us | 906.5 us | 100.0% |
| `vec_post_churn_sel_10pct` | 1,805.6 us | 1,953.1 us | 2,028.2 us | 100.0% |
| `vec_post_churn_sel_50pct` | 1,117.1 us | 1,186.5 us | 1,269.7 us | 100.0% |

### 3. Full-Text (BM25F) & FuzzyLabel Scale (`50,000` docs)
- Load + index: `1,487.8 ms` | `data.mdb = 36.03 MiB` | `RSS = 141.0 MiB`

| Workload | Phase 1 p50 | Phase 1 p95 | Phase 1 p99 | Notes |
|---|---:|---:|---:|---|
| `bm25f_and_2terms_top20` | 1,355.0 us | 1,400.0 us | 1,415.3 us | `hits=20` |
| `bm25f_or_3terms_top20` | 1,976.8 us | 2,055.2 us | 2,158.6 us | `hits=20` |
| `bm25f_phrase_top20` | 4,563.8 us | 4,718.7 us | 4,862.4 us | `hits=20` (Phase 3 BP128 + positional skip target) |
| `fuzzy_label_dist1` | 51,517.6 us | 54,164.5 us | 59,150.1 us | `hits=1` (Phase 2 Levenshtein DFA B+Tree seek target) |

### 4. Graph Scale (`50,000` nodes, `250,000` edges)
- Build: `1,548.1 ms` | `data.mdb = 132.55 MiB` | `RSS = 273.0 MiB`

| Workload | Phase 1 p50 | Phase 1 p95 | Phase 1 p99 | Notes |
|---|---:|---:|---:|---|
| `graph_weak_components_repeated` | 192,089.6 us | 205,850.3 us | 205,850.3 us | `components=3` (Phase 2 epoch-cached CSR target) |
| `graph_scc_repeated` | 180,573.1 us | 195,866.8 us | 195,866.8 us | `sccs=708` (Phase 2 epoch-cached CSR target) |

### 5. Concurrent Write & Watch Fanout Scale

| Workload | Phase 1 p50 | Phase 1 p95 | Phase 1 p99 | Throughput / Notes |
|---|---:|---:|---:|---|
| `write_strict_1threads` | 10,072.3 us | 13,085.4 us | 16,417.0 us | `91.1 commits/s` |
| `write_strict_4threads` | 14,953.6 us | 193,939.8 us | 246,883.2 us | `77.5 commits/s` |
| `write_strict_16threads` | 20,997.8 us | 768,973.6 us | 1,154,042.7 us | `74.8 commits/s` (Phase 4 Strict group-commit target) |
| `write_grouped_1threads` | 53.8 us | 78.5 us | 777.8 us | `13,729.8 commits/s` |
| `write_grouped_4threads` | 49.2 us | 825.8 us | 2,827.6 us | `12,330.3 commits/s` |
| `write_grouped_16threads` | 49.5 us | 6,156.0 us | 76,657.5 us | `5,547.2 commits/s` |
| `watch_notify_100_active` | 24.6 us | 55.8 us | 494.1 us | 100 active watches |
| `watch_notify_1000_active` | 36.4 us | 68.7 us | 85.4 us | 1,000 active watches |
| `watch_notify_2000_active` | 74.0 us | 160.9 us | 178.9 us | 2,000 active watches (Phase 4 sub-linear watch fanout target) |

---

## Phase 2 Measurements (Query Engine, Covering Scans & Graph Cache)

Measured via `cargo xtask bench-scale -- --scale full` on the same machine after Phase 2 (`feat/elmdb-v2-p2-query-covering-graph`):

| Workload | Phase 1 p50 | Phase 2 p50 | Phase 2 p99 | Speedup (p50) | Optimization |
|---|---:|---:|---:|---:|---|
| `compound_eq2_range_order_desc_limit20` | 6,215.2 us | **11.3 us** | 18.2 us | **550×** | Compound `Value` prefix + trailing range + aligned reverse order pushdown |
| `exists_50pct_early_stop` | 84.3 us | **3.9 us** | 4.8 us | **21.6×** | Pull-based `ValueIndexChunkCursor` + `demand=1` early stop |
| `fuzzy_label_dist1` | 51,517.6 us | **33.1 us** | 38.3 us | **1,556×** | Case-aware Levenshtein DFA B+Tree guided cursor seek (`TAG_MAIN` + `TAG_LONG`) |
| `graph_weak_components_repeated` | 192,089.6 us | **1,295.9 us** | 2,258.6 us | **148×** | Epoch-cached immutable `Arc<CsrGraph>` + zero-alloc Union-Find |
| `graph_scc_repeated` | 180,573.1 us | **3,679.4 us** | 5,402.3 us | **49×** | Epoch-cached immutable `Arc<CsrGraph>` |

---

## Phase 3 Measurements (SIMD/SQ4 Vectors, ACORN Filtered ANN, BP128 + `TAG_POS` Phrase Search, Health Telemetry)

Measured via `cargo run --release -p elmdb --example bench_scale -- --scale full` on the same machine after Phase 3 (`feat/elmdb-v2-p3-vec-text-maintenance`):

### Vector Scale & Churn (`20,000 × 384d` clustered)
- **SQ8 build (`20k × 384d`):** `190.3 s` → **`58.4 s`** (**3.26× faster** via 8-lane pure-Rust auto-vectorized integer kernels + zero-alloc `BorrowedHnswNode`)
- **SQ4 build (`20k × 384d`):** `190.3 s` → **`39.0 s`** (**4.88× faster**), `data.mdb = 63.92 MiB` vs `81.84 MiB` (**22% smaller DB, ~50% smaller HNSW vector payload**; `1536d` payload `< 800 B`)

| Workload | Phase 1 p50 | Phase 3 p50 | Phase 3 p99 | Speedup (p50) | Recall@10 |
|---|---:|---:|---:|---:|---:|
| `vec_fresh_sel_0.5pct` | 142.1 us | **105.2 us** | 154.5 us | **1.35×** | 100.0% |
| `vec_fresh_sel_2pct` | 509.8 us | **342.9 us** | 350.7 us | **1.49×** | 100.0% |
| `vec_fresh_sel_5pct` | 1,238.9 us | **925.9 us** | 1,073.4 us | **1.34×** | 100.0% |
| `vec_fresh_sel_10pct` | 2,991.9 us | **1,824.5 us** | 2,545.0 us | **1.64×** | 100.0% |
| `vec_fresh_sel_50pct` | 1,737.3 us | **1,062.0 us** | 1,584.4 us | **1.64×** | 100.0% |
| `vec_post_churn_sel_0.5pct` | 99.0 us | **79.0 us** | 87.0 us | **1.25×** | 100.0% |
| `vec_post_churn_sel_2pct` | 386.0 us | **254.5 us** | 328.3 us | **1.52×** | 100.0% |
| `vec_post_churn_sel_5pct` | 891.8 us | **698.3 us** | 908.3 us | **1.28×** | 100.0% |
| `vec_post_churn_sel_10pct` | 1,805.6 us | **1,407.7 us** | 1,955.7 us | **1.28×** | 100.0% |
| `vec_post_churn_sel_50pct` | 1,117.1 us | **1,016.5 us** | 1,310.7 us | **1.10×** | 100.0% |
| `vec_sq4_fresh_sel_10pct` | — | **1,906.8 us** | 2,519.4 us | — | 100.0% |
| `vec_sq4_fresh_sel_50pct` | — | **1,364.7 us** | 1,865.7 us | **1.27× vs Ph1 SQ8** | 100.0% |

### Full-Text (BM25F BP128 + `TAG_POS` Positional Skip Blocks, `50,000` docs)

| Workload | Phase 1 p50 | Phase 3 p50 | Phase 3 p99 | Notes |
|---|---:|---:|---:|---|
| `bm25f_phrase_top20` | 4,563.8 us | **2,964.3 us** | 2,996.9 us | **1.54× faster** (zero `StoredDoc` zstd decompression via `TAG_POS` + single-pass `search_bmw_full`) |
| `bm25f_and_2terms_top20` | 1,355.0 us | 1,517.7 us | 1,543.0 us | BP128 bitpacked 128-doc blocks (<= 240 B/block) |
| `bm25f_or_3terms_top20` | 1,976.8 us | 2,354.0 us | 2,417.6 us | BP128 bitpacked 128-doc blocks |

---

## Phase 4 Measurements (Strict Group-Commit & Sub-Linear Watch Fanout)

Measured via `cargo run --release -p elmdb --example bench_scale -- --scale full --only writes` on the same machine after Phase 4 (`feat/elmdb-v2-p4-groupcommit-watches`):

### Concurrent `Strict` Group-Commit Coalescing
| Workload | Phase 1 Throughput | Phase 4 Throughput | Phase 1 p95 / p99 | Phase 4 p95 / p99 | Speedup |
|---|---:|---:|---:|---:|---:|
| `write_strict_1threads` | 91.1 commits/s | 78.9 commits/s | 13.1 ms / 16.4 ms | 16.0 ms / 16.9 ms | single-thread fsync floor |
| `write_strict_4threads` | 77.5 commits/s | **169.6 commits/s** | 193.9 ms / 246.9 ms | **27.9 ms / 30.9 ms** | **2.19× throughput, 8.0× lower p99** |
| `write_strict_16threads` | 74.8 commits/s | **563.9 commits/s** | 769.0 ms / 1,154.0 ms | **35.6 ms / 45.9 ms** | **7.54× throughput, 25.1× lower p99** |
| `write_grouped_1threads` | 20,762 commits/s | 19,288 commits/s | 0.08 ms / 0.14 ms | 0.05 ms / 0.51 ms | parity |

### Sub-Linear Watch Fanout (`SlotRangeArena` Interval Tree + `TopKWatermark`)
| Workload | Phase 1 p50 / p95 | Phase 4 p50 / p95 | Notes |
|---|---:|---:|---|
| `watch_notify_100_active` (cold empty DB) | 24.6 us / 55.8 us | **23.7 us / 51.7 us** | 50 `Eq` + 50 empty Top-10 |
| `watch_notify_1000_active` (cold empty DB) | 36.4 us / 68.7 us | **28.7 us / 40.0 us** | 500 deduped `[0x04,0x05)` + 500 empty Top-10 |
| `watch_notify_2000_active` (cold empty DB) | 74.0 us / 160.9 us | **59.0 us / 65.5 us** | **2.46× faster p95** even when all 1,000 empty Top-10 watches must dirty |
| `watch_notify_100_steady` (Top-K watermark) | — | **21.8 us / 25.2 us** | 50 `Eq` + 50 seeded Top-10 (`total_due_after_50=25`, 0 Top-10 false positives) |
| `watch_notify_1000_steady` (Top-K watermark) | — | **21.5 us / 49.1 us** | 500 `Eq` + 500 seeded Top-10 (`total_due_after_50=25`, flat O(log W) scaling) |
| `watch_notify_2000_steady` (Top-K watermark) | — | **20.8 us / 25.9 us** | **3.56× faster p50, 6.21× faster p95** vs Phase 1; watch overhead `< 1 us` at 2,000 watches |



