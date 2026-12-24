# 0001: Declarative SyncPlan and Reachability-Based Mod Pruning

## Status
Accepted

## Context
Mod lifecycle operations (`add`, `remove`, `update`, `sync`, `server sync`, `verify`) previously orchestrated fine-grained file operations, SHA-1 checksums, and lockfile mutations across 6 separate CLI commands. This caused duplicated logic, left orphaned transitive dependencies behind on mod removal, risked lockfile wiping on launch, and made testing dependent on live network calls and filesystem state.

## Decision
We consolidated all mod reconciliation behind a deep `ModSync` module (`src/mc/modsync.rs`) that separates pure planning from side-effect execution:
1. `ModSync::plan_*` produces a declarative `SyncPlan` (`to_download`, `to_delete`, `target_lock`) with zero disk or network I/O, forming an isolated test surface.
2. `ModSync::plan_remove` performs in-memory mark-and-sweep reachability from declared dependencies, automatically pruning transitive dependencies that are no longer reachable while safely preserving shared dependencies and untracked local jars.
3. `ModSync::apply` atomically deletes obsolete files, downloads missing artifacts, and commits `mcv.lock`.
