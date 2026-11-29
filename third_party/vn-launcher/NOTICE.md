# VN Launcher attribution

Upstream: https://github.com/vietanh-1208/vn-launcher

Pinned commit: `a71603ce56d1745c9ed5802fd841460c89c2d721`. MIT license in this directory. Copyright (c) 2026 Nguyễn Trọng Việt Anh (Vanh).

Imported verbatim: famous_mods.json, famous_packs.json, famous_shaders.json (under apps/desktop/src/vn-catalog). The Modrinth search adapter is adapted from src/modrinth.rs. It uses structured facets, exact version/loader filters, bounded responses, no redirects and no downloads. React interface is newly written. Catalog descriptions are upstream editorial metadata, not benchmark or compatibility guarantees. No upstream updater, binaries, auth, installer, GPU registry settings or automatic game file changes are imported.

The One-click Mod Manager adapts the upstream project-version lookup, required dependency traversal, and primary-file selection from `src/modrinth.rs` at the same pinned commit. The exact-version resolver, conflict detection, SHA-512 verification, private staging and Forge publication are tlauchcraft implementations.
