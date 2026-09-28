# Minecraft Version Manager (mcv)

High-performance CLI manager for Minecraft instances, mod dependencies, loaders, and dedicated servers.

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
