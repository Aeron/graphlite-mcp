# Decision: Remove semantic code search

## Decision

GraphLite looks up symbols by name, lists symbols in a file, and follows graph
edges. Agents choose what to inspect and verify answers in source. GraphLite
no longer ranks symbols by embedding similarity. See the
[current navigation workflow](../graph.md#navigation-workflow).

The [December 2026 replay](../benchmarks.md#semantic-search-replay) found that
semantic search made indexing slower and increased memory use. It did not
improve task success or reduce tool calls. We first made semantic search
opt-in. Agents rarely used it in day-to-day work, though we did not track use
systematically. Making it optional cut the default runtime cost. We still had
to maintain model inference, settings, vector storage, and refresh code.

The [graph schema](../graph.md#graph-schema) keeps the graph and its maintenance
data. It drops vectors, model metadata, and stored source snippets. The change
landed before the first release, so GraphLite could reject incompatible caches
without bumping the schema version. See the
[upgrade steps](../configuration.md#upgrade-from-a-build-with-semantic-search).

## When to revisit

Revisit the decision if agents repeatedly fail at real navigation tasks in
large, unfamiliar repositories after revising text searches and checking
likely files. Run multiple sessions and let agents revise semantic queries.
Compare task success, effort, and indexing cost with the file-outline
workflow. Run a separate replay to measure the cost of CoreML, the backend
used by the unmodified historical build.
