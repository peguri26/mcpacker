# Minecraft Version Manager (mcv)

One Rust package distributing two command-line tools: `mcv` manages client instances and `mcvx` manages dedicated servers. Both share instance, lock, metadata, source policy and artifact transfer modules.

## Language

**Instance**:
A configured Minecraft game installation directory containing an `mcv.toml` specification, isolated game data, and an optional `mcv.lock`.
_Avoid_: Profile, environment, installation

**Lockfile**:
The machine-generated `mcv.lock` recording exact artifact versions, SHA-1 checksums, download sources, and dependency edges for an instance.
_Avoid_: Lock, frozen-manifest

**SyncPlan**:
A declarative, side-effect-free specification of changes required to synchronize an instance, enumerating artifacts to download, stale files to delete, and the updated lockfile.
_Avoid_: Diff, change-set, transaction

**DeclaredDependency**:
A top-level mod requirement stated by the user in `mcv.toml [dependencies]`, specifying a project slug and version constraint.
_Avoid_: Direct-mod, root-mod

**LockedDependency**:
A concrete, fully-resolved mod artifact pinned in `mcv.lock`, including its exact release ID, file hash, side compatibility, and direct required edges.
_Avoid_: Resolved-mod, pinned-jar

**SideFilter**:
An environment discriminator (`Client`, `Server`, `Both`) dictating which mod artifacts are materialized in a specific instance context.
_Avoid_: Environment-rule, target-side

**Target**:
What a resolution is solved for: the Minecraft version, the loader, and the prerelease policy. The client/server dimension is deliberately *not* part of it — it is a marker in the lockfile.
_Avoid_: Profile, settings, config

**Universal lock**:
One `mcv.lock` resolved independently of instance side, so the same lock serves a client and a dedicated server; `mcv sync` applies the side marker per instance. Follows uv's universal resolution.
_Avoid_: Shared lock, server lock

**Resolution**:
The outcome of solving declared dependencies for a `Target`: the mods to install, the `Diagnostic`s explaining what could not be resolved, and the `Change`s relative to the current lock.
_Avoid_: Solve, dependency-tree, plan

**Diagnostic**:
A severity-graded, attributed finding produced by a `Resolution`: what is wrong, which declared chain pulled it in, and how to fix it. A `Blocker` makes a resolution incomplete; an unverifiable fact is a `Warning`, never a silent pass.
_Avoid_: Error, warning, log-line

**PackPlan**:
A validated selection of the exact artifacts and override paths from an imported Modrinth or CurseForge manifest for one target side. It preserves the pack's concrete Minecraft and loader versions without re-resolving them to the latest versions.

**ServerLaunch**:
A versioned description of the installed server's actual startup JAR or platform-specific Forge/NeoForge arguments, Java executable and memory. Written after successful installation; used by both `mcvx run` and generated start scripts.
