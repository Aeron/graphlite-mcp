## Semantic search

Use `graph_semantic_search` to find code by intent when names are unknown. Embed one chunk per symbol: language, kind, FQN, and first 2,000 chars of symbol content. Rust and Go include up to 500 chars of adjacent leading comments before AST node source. Source and queries stay on the machine. No API key.

No language or kind filter: ANN via vector index. Either filter: exact cosine scan. Missing result? Drop filters first, then try different words. Search uses embeddings, not keywords.

The worker refreshes pending embeddings on startup, after `graph_index`, and after watcher batches. Each selected model loads lazily, once across projects.
