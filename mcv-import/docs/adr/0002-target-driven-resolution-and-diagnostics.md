# 0002: Target-Driven Resolution with Three-Valued Diagnostics

## Status
Accepted

## Context
`mcv lock` re-resolves declared mods by picking the newest version whose `game_versions`/`loaders`
contain the instance target (`src/mc/modrinth.rs::pick_version`). Everything the mod ecosystem can
say about a target is already available per version, but the resolver uses almost none of it:

- A mod with no compatible version is a hard `bail!` for a declared mod and a `warn!` + silent skip
  for a transitive one, so "what will break if I change Minecraft version" cannot be answered.
- There is no notion of a dependency being *unverifiable*: a required edge whose target has no
  version metadata is treated exactly like a satisfied one.
- Every relock jumps to the newest compatible version. `uv` distinguishes `lock` (keep what
  satisfies the constraints) from `lock --upgrade`; `mcv` does not, so changing one input
  rewrites unrelated mods.
- Diagnostics carry no attribution: nothing says which declared mod pulled in the failure.
- The lockfile records `version_id` but not `version_number`, so a requirement can never be
  re-evaluated against an existing lock offline, and it records no solve inputs at all, so the
  same `mcv.lock` can resolve differently at different times as upstream metadata changes.

Research (see `docs/research/mc-package-management-landscape.md`) shows no existing tool closes
this: Modrinth's own feature requests `#228`/`#912` are closed unimplemented, `packwiz migrate`
only edits version fields, ModLint does full static diagnostics but no resolution, and the
declarative tools (shard, lobbify-anvil, Polymerium, mcman) have no solver at all.

## Decision
Make target-driven resolution a pure, first-class module (`src/mc/resolve.rs`) and treat its
output as a plan plus a diagnostic report, mirroring the `SyncPlan` split from ADR 0001.

1. **`resolve(target, declared, current, index) -> Resolution` is pure.** No disk, no network.
   Candidate versions come from a `CandidateIndex` trait; the registry cache, the jar-facts layer
   and the user's current lock are implementations of it. Tests drive it with in-memory fixtures. It
   makes up to `MAX_ATTEMPTS` attempts: when a set of choices has blockers, the mod that *declared*
   the unsatisfied requirement is moved to its next-best candidate and the version that failed is
   ruled out for the rest of the solve, so the resolver can avoid a conflict instead of only
   reporting it. The bound is deliberate — most resolutions never need to backtrack — and a
   resolution that succeeds after backtracking carries a `Note` naming the versions it avoided.

   Because the resolver is pure, it cannot read a jar itself. The index does that between resolves:
   a version the answer selected whose bytes nobody has read is downloaded (within a byte and count
   budget), parsed into the same fact store the resolver reads from, and the resolution is redone.
   One `lock` therefore settles on a set that works, rather than being judged only after `sync` has
   put the jars on disk. A resolution that leaves versions unread says so in a `Warning` — unknown
   is not the same as fine, and it must not read as verified.
2. **Three-valued logic.** Every edge evaluates to `Satisfied`, `Violated` or `Unknown`. `Unknown`
   (no version metadata for the target project, e.g. an untracked local jar) never counts as
   satisfied; it is reported as a warning rather than silently passing.
3. **Minimum-change is the default policy.** A locked version that still satisfies the target and
   the declared requirement is kept; only what the target forces is moved. `Change` records
   `Added` / `Kept` / `Upgraded` / `Downgraded` / `Dropped` so callers can show a real diff.
4. **Diagnostics are the product.** Each carries a severity (`Blocker` / `Warning` / `Note`), a
   kind, the project it is about, the `required_by` chain that pulled it in (the "why"), a plain
   explanation and a suggested fix. An unresolved mod is reported, never silently dropped: it is
   left out of `mods` and the resolution is marked incomplete.
5. **Facts carry provenance.** `Registry` (what the platform declares), `Jar` (what the real bytes
   declare) and `Curated` (known-bad combinations that no metadata can express). Constraints from
   the registry are coarser than from jars, and neither can see mixin/runtime conflicts. Where both
   speak about the same dependency and kind the jar wins, because it names the range it needs; a
   dependency on a module that another jar *bundles* is checked by presence only, since the module's
   version and its bundle's version are unrelated numbers. Facts exist only for jars already
   downloaded, so they refine a resolution instead of driving it.
6. **Index is layered fuel, not the engine**: registry snapshot (cached, with a digest recorded in
   the lock) → jar facts keyed by SHA-1 (derived locally from content-addressed bytes) → identity
   (Modrinth sha1/sha512 and CurseForge murmur2 fingerprints map any local jar to a project) →
   curated rules. `Source` implementations advertise capability flags (bulk lookup, dependency
   edges, fingerprint lookup, redistributable files, version ranges) and the resolver degrades
   instead of assuming parity between Modrinth and CurseForge. Two numbers the probe already
   measured: Modrinth declares a required dependency for only ~40% of sampled mods and pins a
   `version_id` on 1 of 33 edges; on CurseForge 37% of sampled mods forbid third-party
   distribution (see `docs/research/mc-package-management-landscape.md` §7).
7. **The lock records the solve inputs** (target mc/loader, prerelease policy, `--exclude-newer`
   cutoff), each entry's `version_number`, and **which registry each entry came from** — the project
   key carries it, so a CurseForge `jei` and a Modrinth `jei` are never the same entry. The *route*
   (a registry's own API or a community mirror) is reported by `mcv doctor` rather than locked: it
   changes how fresh an answer is, not which project it names, and writing it into every lock would
   make an installation's configuration look like part of the resolution. This is how a locked set
   can be re-checked offline and reproduced later. The lock is *universal*: instance side is a marker
   (`LockedMod.side`) applied by `sync`, not a solve constraint, so one lock serves client and server
   (uv's universal resolution).
8. **A project key names its registry, and a route declares what it can answer.** A key from the
   default registry stays bare (`sodium`, `AANobbMI`) and a key from any other carries its prefix
   (`cf:238222`), so every existing lock keeps its meaning and only the non-default case is marked.
   What can be answered is a property of the *route*: CurseForge's own API needs a key, and the
   community mirror needs none while serving projects, files, hashes, dependency edges and — as of
   October 2026 — fingerprint lookups too, so a key is a configuration choice rather than the price
   of identifying a jar. Nothing assumes more than its route advertises — a lookup that cannot happen
   is reported as `Unknown` rather than guessed — and `mcv doctor` prints which route this install
   uses and what it cannot answer. Keys are never extracted, borrowed or bundled: a route that needs
   one is simply not used until the user supplies their own. The identity layer follows the same
   rule: where a route supports `hash_lookup`, a file's hash names the project it belongs to, which
   is how a jar downloaded by hand stops being an opaque file. CurseForge is read through the
   community mirror when no key is configured, which is a courtesy rather than a right: requests
   carry mcv's own user agent. Artifact downloads go through CurseForge's own CDN — its API hands out
   `edge.forgecdn.net`, which refuses a request without a key, so the same path is fetched from
   `mediafilez.forgecdn.net`, the official host that does not.
9. **Non-goal:** promising that a resolution boots the game. Undeclarable conflicts (mixin,
   registry, load order, resource overrides) are reported as heuristics and curated rules, never as
   guarantees.

## Consequences
- The resolver becomes the test surface: fixtures are candidate tables, so no network or filesystem
  is needed to state "this mod cannot follow me to 1.21.5, and here is who dragged it in".
- Backtracking is deliberately out of scope for the first iteration (L0/L1: filter, closure,
  three-valued evaluation, attribution). Constraint-driven backtracking and negative-edge
  propagation land later without changing the module's interface.
- `curseforge` support can therefore start coarse (project-level edges) and still be useful,
  because jar facts refine it; the reverse (assuming CurseForge edges are constraints) would
  produce confident wrong answers.
- Blockers mean "we could not fully answer", not "we refused to act": callers decide whether to
  apply a partial plan, and `Diagnostic` is the only place that decision is explained.
