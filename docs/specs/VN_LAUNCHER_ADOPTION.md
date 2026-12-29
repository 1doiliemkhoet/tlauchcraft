# VN Launcher adoption

This branch imports a pinned MIT catalog and adapts its read-only search logic. No existing install/launch paths are changed. Tests cover search facet validation and offline filtering; real Windows/live API acceptance is pending.

## Follow-up work

- Version-specific Modrinth dependency planning (exact version, loader, required dependency graph; no silent cross-version fallback).
- Verified staging and transactional publish, without mutating a verified Forge instance. Re-audit receipts and LAN fingerprints before enabling Play.
- Opt-in performance presets, separate from existing modpacks. Gate JVM flags by Java vendor/major, benchmark against unmodified baseline, do not overwrite user options. No advertised FPS percentage without measurements.
- Java auto-download, Fabric and NeoForge integration only through existing trusted runtime contracts.

## Windows acceptance

Open Modpack library. Confirm offline suggestions, then search Forge 1.20.1 JEI, Fabric 1.21.1 Sodium, shaders and resource packs; verify error handling offline. Existing Vanilla and Forge Play must remain intact. No downloads are implied by search.

## Opt-in memory presets

The Java settings page offers light (2 GiB), balanced (4 GiB), and heavy (8 GiB) Xmx suggestions capped by installed physical memory, not available RAM. Existing 8 GiB default and manual limits remain unchanged. Suggestions are not saved until the existing Save action and are not benchmark claims. JVM collector flags and mod injection remain out of scope pending version-specific validation.
