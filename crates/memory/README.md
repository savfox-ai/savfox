# Memory index

Run `MemoryManager::sync_all` after changing the embedding provider, model, vector dimensions, chunk size, overlap, session indexing or chunking algorithm. The published SQLite generation stays readable until the next one commits. A cancelled or failed sync discards its temporary tables. A concurrent writer invalidates the staged generation, so retry the sync. Manual entries keep their IDs and original text.

Chunking version 2 splits long lines at Unicode character boundaries and counts overlap against the estimated token budget. A zero budget produces no chunks. Run a sync after upgrading from version 1 to rebuild existing file and session entries before vector search.

Keyword search uses SQLite FTS5 with the Unicode61 tokenizer. Whitespace-separated terms are quoted and combined with AND. Order and adjacency do not matter. Underscores and percent signs are token characters. Chinese text without word boundaries is a contiguous token. This is not a substring search. BM25 ranks all matching documents before the result limit.

## Local retrieval baseline, 2026-12-12

Windows x64, Rust 1.99 test profile, local SQLite. Each size used a fresh process. Set `SAVFOX_BENCH_CHUNKS` to 10000 or 100000 and run `cargo test -p savfox-memory retrieval_baseline -- --ignored --nocapture`. One warmup preceded 20 measured calls per path, with K = 10. The nearest-rank P95 is sample 19. Every hundredth chunk contains the two query terms in reverse order around another word. All others contain a single unrelated token. The vector query scans every row, using 16 float32 components.

| Chunks | FTS matching rows | Keyword P95 | Vector rows scanned | Vector P95 | Process peak working set |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10,000 | 100 | 0.306 ms | 10,000 | 15.75 ms | 12.2 MiB |
| 100,000 | 1,000 | 4.27 ms | 100,000 | 529.18 ms | 14.8 MiB |

Matching rows are the known FTS candidate counts in this corpus, not internal SQLite page reads. Peak working set was sampled from the Windows test process every 10 ms and includes fixture setup and both searches. These figures exclude provider latency and do not predict performance for production vector dimensions.
