# Upstream v0.23.5 + OneLauncher Parity Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Merge upstream Modrinth v0.23.5 into `feat/curseforge-source`, restore the source-switch prompt, and land the highest-value OneLauncher-derived parity fixes without regressing the fork's no-ads behavior.

**Architecture:** Upstream is merged first so every fix targets current code. The fork keeps its ad-free UI and no-op analytics stub, while adopting upstream's new analytics backend and telemetry setting. OneLauncher contributes four small algorithms, not its provider architecture: a corrected CurseForge MurmurHash2, base game-version normalization, scoped duplicate detection (deferred), and lookup-state reporting (deferred). The fork already has richer dual-source modeling than OneLauncher.

**Tech Stack:** Rust (`packages/app-lib`, `theseus`), Vue 3 + Tauri (`apps/app-frontend`), SQLx SQLite, pnpm + Turborepo, NSIS installer.

**Spec:** OneLauncher research findings (2026-11-28), repo `https://github.com/Polyfrost/OneLauncher` at v2.13.0, plus the upstream merge at `upstream/main` (`1d0aac58b`, v0.23.5).

## Global Constraints

- No ads, paid features, or official Modrinth Hosting UI.
- Keep CurseForge-first parity and the user-supplied CurseForge API key. Never add a baked-in key.
- OneLauncher is GPL-3.0-only; the launcher packages are GPL-3.0-only. Copy algorithms only, keep attribution, never copy Polyfrost branding assets.
- Preserve profiles, instances, the content store, settings, cookies, localStorage, and Java presets during cache cleanup.
- No new dependencies for what the standard library or an existing crate already does.
- Do not regress the fork's existing batching: CF `POST /mods` + `latestFilesIndexes`, `/v2/version_files/update_many`, the 20 req/60 s CF pacer, and sha512 content-store deduplication.

## Review Focus

- A CurseForge file whose byte length modulo 4 is 2 or 3 must produce the same fingerprint as the reference MurmurHash2. This is the failure mode that silently mislabels external jars.
- A pre-release game version (`1.21.1-rc1`) must match CF files listed for `1.21.1`, and an empty CF version list must not be treated as "incompatible".
- The source pill must remain a real `<button>` for every non-locked item and must open the confirmation modal even when the parent listener detection is unavailable.
- Upstream's ads code must not return through the merge; no `@/helpers/ads.js` import may remain in the app.
- The merged app must still compile and package after upstream's analytics, skins, and auth refactors.

---

### Task 1: Merge upstream v0.23.5

**Files:**
- Modify: all files reported by `git diff --name-only --diff-filter=U` during the merge.
- Preserve: `packages/app-lib/src/api/logs.rs` Modrinth-session redaction, `apps/frontend` link-code auth, CF parity files.

**Interfaces:**
- Consumes: `upstream/main` at `1d0aac58b`.
- Produces: a merge commit on `feat/curseforge-source` with no conflict markers.

- [x] **Step 1: Fetch and merge upstream**

Run: `git fetch upstream --prune && git merge upstream/main`
Expected: conflicts only in the files listed in the merge output.

- [x] **Step 2: Resolve source conflicts**

Keep upstream fixes plus fork behavior: both analytics and CF imports in `install/runner.rs`; upstream constants in `state/process.rs`; shared `CensoredString` plus fork `censor_modrinth`; dual auth flows; upstream avatar cleanup; upstream game-awards imports.

- [x] **Step 3: Resolve locales and lockfile**

Keep both fork source-filter keys and upstream game-awards keys. Regenerate `pnpm-lock.yaml` with `pnpm install --lockfile-only`.

- [x] **Step 4: Reject ads**

Remove every `@/helpers/ads.js` import and ad-consent block reintroduced by upstream.

- [x] **Step 5: Verify no markers remain**

Run: `rg -n "^<<<<<<<|^=======|^>>>>>>>" apps packages --glob '!pnpm-lock.yaml'`
Expected: no output.

- [x] **Step 6: Frontend checks**

Run: `pnpm prepr:frontend:lib && pnpm prepr:frontend:app`
Expected: both exit 0.

---

### Task 2: Restore the source-switch confirmation prompt

**Files:**
- Modify: `packages/ui/src/layouts/shared/content-tab/components/ContentCardItem.vue`
- Modify: `apps/app-frontend/src/pages/instance/content/index.vue`

**Interfaces:**
- `ContentCardItem` emits `switchSource` with no payload; the table maps it to an item id; the page resolves the item and calls `handleSwitchSource(item)`.

- [x] **Step 1: Bind the listener directly**

`@switch-source="ctx.switchSource ? handleSwitchSourceById : undefined"` compiles to an inline handler that evaluates the conditional and returns the function without calling it. Bind `@switch-source="handleSwitchSourceById"`; the handler already no-ops when the context callback is absent.

- [x] **Step 1b: Remove the fragile listener-detection gate**

`canSwitchSource` must be `computed(() => !props.locked)`. A source pill with a package source is always a button; an unhandled emit is a no-op.

- [x] **Step 2: Wait for the modal ref before showing**

In `handleSwitchSource`, `await nextTick()` before `confirmSourceSwitchModalRef.value?.show()`.

- [ ] **Step 3: Runtime check**

Launch a dev build, open an unmanaged instance, click a non-locked source pill.
Expected: the "Switch source?" modal appears immediately, then resolves to available or unavailable.

- [x] **Step 4: Frontend check**

Run: `pnpm prepr:frontend:lib && pnpm prepr:frontend:app`
Expected: exit 0.

---

### Task 3: Fix the CurseForge MurmurHash2 tail

**Files:**
- Modify: `packages/app-lib/src/util/murmur2.rs`
- Modify: `packages/app-lib/src/state/instances/commands/list_content.rs`

**Interfaces:**
- `pub fn murmur2(data: &[u8]) -> u32` keeps its signature.
- Local cache key becomes `local-fingerprint-v2-...` so stale v1 fingerprints are never reused.

- [x] **Step 1: Add reference vectors**

```rust
assert_eq!(murmur2(b"ab"), 1692487918);
assert_eq!(murmur2(b"abc"), 1621425345);
assert_eq!(murmur2(b"hello world"), 2824650221);
```

- [x] **Step 2: Replace the tail match with fall-through folding**

Use a single 32-bit accumulator; fold every full 4-byte chunk, then `hash = (hash ^ chunk) * M` for the partial tail. Strip `0x09 0x0a 0x0d 0x20` without allocating a copy.

- [x] **Step 3: Bump the cache key**

Change `local-fingerprint-v1` to `local-fingerprint-v2` in `local_fingerprint_cache_key`.

- [x] **Step 4: Run the tests**

Run: `cargo test -p theseus --lib util::murmur2`
Expected: all murmur2 tests pass.

---

### Task 4: Normalize CurseForge game versions

**Files:**
- Modify: `packages/app-lib/src/api/curseforge/normalize.rs`
- Modify: `packages/app-lib/src/state/instances/commands/check_content_updates.rs`
- Modify: `packages/app-lib/src/state/instances/commands/apply_content_install.rs`
- Modify: `packages/app-lib/src/api/pack/install_curseforge.rs`

**Interfaces:**
- `pub fn base_game_version(version: &str) -> &str`
- `pub fn game_version_matches(candidate: &str, target: &str) -> bool`

- [x] **Step 1: Add the helpers**

`base_game_version` strips a `-suffix` only when the base contains a dot, so `rd-132211` is preserved. `game_version_matches` compares the normalized forms.

- [x] **Step 2: Apply to CF index and file filters**

Use `game_version_matches` in `curseforge_latest_compatible_latest`, `curseforge_file_for_context`, and `curseforge_latest_compatible_file`. Treat an empty `file.game_versions` list as compatible.

- [x] **Step 3: Apply to blocked-file substitution**

Use `game_version_matches` in `install_curseforge.rs` before accepting a Modrinth SHA1 substitute.

- [x] **Step 4: Add the normalization test**

```rust
assert_eq!(base_game_version("1.21.1-rc1"), "1.21.1");
assert_eq!(base_game_version("rd-132211"), "rd-132211");
assert!(game_version_matches("1.21.1-pre2", "1.21.1"));
```

- [x] **Step 5: Run the tests**

Run: `cargo test -p theseus --lib api::curseforge::normalize`
Expected: all normalize tests pass.

---

### Task 5: Start bulk downloads largest-first

**Files:**
- Modify: `packages/app-lib/src/state/instances/commands/apply_content_update.rs`

- [x] **Step 1: Sort the planned downloads**

After collecting `planned`, call `planned.sort_by_key(|download| std::cmp::Reverse(download.file_size()))`.

- [x] **Step 2: Verify compile and behavior**

Run: `cargo test -p theseus --lib`
Expected: all tests pass. Manual check: a multi-update install finishes without a large-file tail.

---

### Task 6: Release verification

**Files:**
- Build: `apps/app`
- Clean: `%APPDATA%\ModrinthApp`

- [x] **Step 1: Rust tests and clippy**

Run: `cargo test -p theseus --lib && cargo clippy -p theseus -p theseus_gui --all-targets`
Expected: tests pass; clippy exits 0.

- [x] **Step 2: Frontend checks**

Run: `pnpm prepr:frontend:lib && pnpm prepr:frontend:app`
Expected: exit 0.

- [x] **Step 3: Build the NSIS installer**

Run from `apps/app`: `node node_modules/@tauri-apps/cli/tauri.js build --bundles nsis`
Expected: `target/release/bundle/nsis/Modrinth App_0.2.3-local_x64-setup.exe`.

- [x] **Step 4: Verify the binary**

Confirm the executable contains `wss://api.modrinth.com`, does not contain `ws://127.0.0.1:8000`, and reports `0.2.3-local`.

- [x] **Step 5: Clear caches**

Delete `cache` rows, `%APPDATA%\ModrinthApp\caches`, `meta`, and WebView2 cache directories. Preserve profiles, instances, `store`, settings, cookies, and localStorage.

- [ ] **Step 6: Reviewer**

Dispatch the usual reviewer subagent on the branch diff before handoff.

---

## Review Follow-ups

- [x] Restored `resolvedRoute` and the `isLauncherProtocolV2` import in the website `initAuth`.
- [x] Restored Minecraft refresh-token redaction in `CensoredString::censor`.
- [x] Restored the source-listener gate so the managed-content modal does not render a dead switch button.
- [x] Prefer CF files with real game-version and loader metadata; fall back to metadata-less files only when no strict match exists.
- [ ] Counterpart lookup should reuse the local fingerprint cache instead of re-reading the jar on every source-pill click.
- [ ] Decide whether local builds should default telemetry off instead of inheriting upstream's `TRUE` default.

## Deferred OneLauncher Patches

These were researched and intentionally not implemented this round. Add them only when the trigger fires.

| Patch | Why deferred | Add when |
|---|---|---|
| ETag revalidation for launcher-meta manifests | Needs a cache schema column and a header-returning fetch variant; medium effort | Manifest refresh bandwidth shows up in profiles, or upstream meta starts returning 304s |
| Download stall detection | Medium risk in the shared fetch path; needs careful timeout tests | Users report downloads hanging on flaky connections |
| Retry backoff + jitter + `Retry-After` | Existing fetch fence already fails fast; immediate retries are bounded at 2 | CDN 5xx retry storms appear in logs |
| Single-flight metadata fetches | Requires a keyed shared-future map in `CachedEntry::fetch_many` | Duplicate project/version requests show up in traces |
| Jar `mod_id` duplicate detection | Needs `EmbeddedContentMetadata.mod_id` plus a post-install pass | Mixed-source instances load two copies of the same mod |
| `NotFound` vs `Unreachable` lookup state | Needs a new enum on `SourceCounterpart` and UI copy | Users report misleading "not available on CurseForge" messages |
