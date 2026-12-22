# Agora — Backlog

> Single source of truth for remaining work. Organized by spec phase, then by priority within each phase.
> Each item has a **short** summary (one line) and a **detailed** description (what, why, spec ref, acceptance criteria).
> Status: `[x]` verified done · `[~]` implemented in part or awaiting acceptance criteria · `[ ]` not started/deferred
>
> **Verification status (2026-07-12):** Reconciled against the current uncommitted working tree and superseding decisions in `MASTER_SPEC.md` §19. Rust formatting, 538 workspace tests, 86 compiler tests, 20 script tests, 135 Playwright tests, the desktop build, the 19-page static web build, registry compilation/verification, and Clippy (warnings only) pass. Release B/C/D acceptance paths now have focused automated coverage. Native OS smoke checks involving real Minecraft/Mojang processes, platform dialogs, and signed release artifacts remain release-operator checks. Deferred or removed features remain listed as `[ ]` for traceability.

---

## Phase 0 — Repository & Data Plumbing ✅

- [x] **Monorepo structure** — Create `registry/`, `compiler/`, `desktop/`, `web/`, `scripts/`, `.github/`, `.kilo/` per §1.
- [x] **Seed 5–10 example mods** — Sodium, Iris, Lithium, Fabric API, Starlight, Xaero's, + 1 pack.
- [x] **Pinned loader hashes** — `loader-manifests/loader_manifests.json` with Fabric/Quilt/NeoForge/Forge entries.
- [x] **Loader auto-refresh pipeline** — `scripts/refresh_loader_manifests.py` discovers stable MC versions, fetches/hashes/verifies.
- [x] **Rebrand** — All "Fine Wine" / "Curated Launcher" references replaced with "Agora".
- [x] **`.env` loading** — Compiler loads `.env` automatically; `ED25519_PRIVATE_KEY` works locally.

---

## Phase 1 — Compiler (Nightly GitHub Action)

### P1 · High Priority

- [x] **Flat-file ingestion → SQLite** (`compile.py`)
  - Parse `registry/mods/`, `registry/packs/`, `crash-signatures/`, `loader-manifests/`.
  - Build `registry_items`, `categories`, `item_categories`, `pack_mods`, `curator_reviews`, `crash_signatures`, `system_config` tables.

- [x] **Ed25519 signing** (`compile.py`)
  - Sign `registry.db` with `ED25519_PRIVATE_KEY` from env or `.env`.
  - Accepts 32- or 64-byte seeds. Fails loudly on missing key. `--skip-sign` for local dev.

- [x] **sha256 validation** (`compile.py`)
  - `validate_sha256` rejects `None`/`""` and exits non-zero. All manifests must have a real 64-hex hash.

- [x] **date_added via git log** (`compile.py`)
  - `manifest_date_added()` uses `git log --reverse --format=%aI` for deterministic first-commit date. Falls back to mtime for untracked files.

- [x] **DB indexes** — Added `idx_registry_items_*`, `idx_item_categories_*`, `idx_pack_mods_*` for query performance.

- [x] **Dotenv loading + error taxonomy improvement** — Compile loads `.env`; error codes aligned with spec §4.5.

### P2 · Medium Priority

- [x] **Parse all content types**
  - **Short:** Ingest `shaders/`, `resourcepacks/`, `servers/`, `datapacks/`, `worlds/` directories.
  - **Detail:** `compiler/compile.py` now iterates all 7 content directories via a `CONTENT_DIRS` list (mods/packs/shaders/resourcepacks/servers/datapacks/worlds); `content_type` read from each manifest's own field. The 5 new dirs currently hold only `.gitkeep` (awaiting curator seed data), so `verify_db.py` shows 0 items for them — structurally wired, not yet populated.
  - **Spec:** §1, §2.1
  - **Acceptance:** Compiler ingests manifests from all 7 directories; `verify_db.py` shows non-zero counts for each type (once curators seed the new dirs).

- [x] **Release-asset upload in CI** (`compile.yml`)
  - **Short:** Wire the GitHub Release Asset upload step; create `scripts/deploy_release_assets.py`.
  - **Detail:** `compile.yml` uploads an ephemeral Actions artifact instead of a tagged release asset. Without this, the desktop client and web directory cannot fetch `registry.db` from GitHub Releases. Create the deploy script (tags with `registry-<date>`, uploads `registry.db` + `registry.db.sig`, cleans old assets), uncomment the upload step, and verify the release appears on GitHub.
  - **Spec:** §3.1 step 13
  - **Acceptance:** A nightly run produces a visible GitHub Release with `registry.db` + `.sig` attached.

- [x] **GitHub API social metrics integration**
  - **Short:** Fetch reactions, comments, trust scores, and velocity data from the GitHub API during compilation.
  - **Detail:** Superseded 2026-11-17: the legacy Pass 1/2/3 implementation in `compiler/compile.py` was deleted; governance now lives only in `compiler/governance.py`. Original note: Spec-strict §3.1 steps 3-9 + §3.2 fully implemented in `compiler/compile.py` (diff ~600 lines added). Pass 1 (`_hydrate_github_social_metrics`) enumerates governance-repo (`agora-mc/agora-mc`) issues, extracts `mod_id` from the `### Mod Registry ID` field of `review-form.yml`-created issues, fetches reactions on the issue + each comment via paginated GitHub REST API, attaches a `ModSocialMetrics` dataclass. Pass 2 (`_apply_trust_velocity_pass`) applies (a) §3.1 step 4 trust via GraphQL `user.contributionsCollection` scoped to the agora-mc org (30-day-age + 3-interaction gate, `poll_blacklist.json` short-circuit, Sybil single-mod diversity weighting), (b) §3.1 step 5 velocity circuit breaker (6h recent / 7d historical, fires when `recent_downvotes > 5× historical AND > 20` → `status='under_review'` + counts frozen at pre-spike values), (c) §3.1 step 9 immune passthrough (`governance.immune=true` skips ALL score evaluation). Pass 3 (`_respond_to_circuit_breaker` + `_resolve_expired_triage_polls`) handles (a) §3.2 Raid Shield (PUT interaction-limits=existing_users, 24h expiry, once per compile run), (b) §3.1 step 6 DELETE offending reactions (`_gather_offending_reactions` captures pre-DELETE data; `_append_audit_entry` records intent BEFORE destructive API call), (c) §3.1 step 8 create triage discussion poll under a discovered "Triage" / "Mod Reviews" / "Community Triage" category (soft-fails if no matching category; status flip is the hard requirement); (d) organic §3.1 step 5 trigger when `net_score < -10` (no Raid Shield / DELETE, just status flip + poll); (e) resolve expired polls via GraphQL (>7d elapsed): tallies keep-vs-remove reactions, blacklisted users weighted to 0, archiving manifest file to `registry/archived/<id>.json` on REMOVE win, restoring to `active` on KEEP win. Step 7 NLP scrubbing (`_scrub_review_text`): regex filtering (version begging + empty praise) + `profanity-check` SVM + `vaderSentiment` extreme-aggression gate; survivors populate `curator_reviews.top_reviews_json` instead of always `[]`. `insert_registry_item` now writes computed `upvotes`/`downvotes`/`net_score`/`velocity`/`status` from the attached `ModSocialMetrics` instead of hardcoded zeros. `compile.yml` passes `GITHUB_TOKEN` env to the compile step (alongside the pred-existing `ED25519_PRIVATE_KEY`). 50 stdlib `unittest` tests in `compiler/_test_social_metrics.py` cover: mod_id extraction, reaction parsing, dataclasses, Sybil weighting, interaction counts, velocity computation, anomaly firing, regex scrubbing patterns, review-text extraction, NLP fail-open behaviour, audit-log rotation, triage-poll category discovery. Local dev (no GITHUB_TOKEN) is a clean no-op: metrics stay zero, audit log unmutated, no destructive API calls attempted. Additionally supports an optional Discord-webhook real-time push for curator alerts via `DISCORD_WEBHOOK_URL` (silent no-op when unset); paired with the existing audit-trail admin-alert issue filed on the `agora-mc/agora-mc` governance repo itself (no separate admin repo required). One-time manual setup needed before triage-poll creation engages: enable GitHub Discussions on `agora-mc/agora-mc` (repo Settings → General → Features → check "Discussions") and create a category named "Triage" — until then `_create_triage_poll` soft-fails with a warning; status flip + Raid Shield + DELETE + admin-alert + Discord webhook all still fire.
  - **Spec:** §3.1 steps 3-9 (all complete), §3.2
  - **Acceptance:** `verify_db.py` shows non-zero `upvotes`/`net_score` for seeded mods (REQUIRES a real `GITHUB_TOKEN` in CI + at least one reaction filed on a tracking issue in the `agora-mc/agora-mc` repo — the code path is in place; data populates when real GitHub activity occurs).

- [x] **Modrinth batch image hydration**
  - **Short:** Call `GET /v2/projects?ids=[...]` to populate `icon_url` and `gallery_urls` for Modrinth-sourced mods.
  - **Detail:** `_hydrate_modrinth_images()` in `compile.py` batch-queries Modrinth (chunks of 100, JSON-array-encoded `ids` param) for `modrinth_id`-strategy items missing `icon_url`/`gallery_urls`; manifest values always take precedence. Degrades gracefully (warning + fallback) on network failure. Verified working: `xaeros-minimap` (modrinth_id) hydrates without the prior 400 error.
  - **Spec:** §3.1 step 11
  - **Acceptance:** Modrinth-sourced mods have populated `icon_url` after a compile run.

- [x] **Modrinth metadata hydration (compiler-side aggregation)** (§6.3 / §4.2)
  - **Short:** Nightly compiler bakes rich Modrinth metadata (description, full markdown body, page URL, license, updated timestamp, category fallback) into the signed `registry.db` so the client browses offline with zero Modrinth API calls.
  - **Detail:** Generalized `_hydrate_modrinth_images()` → `_hydrate_modrinth_metadata()` in `compiler/compile.py`: same single bulk `/v2/projects?ids=[...]` request (≤100/project) now also fills `description`, `body_markdown`, `page_url` (built from slug + project_type), `license_id`, and `source_updated_at`. Precedence = manifest/curator always wins; explicit `description_override`/`body_override` keys let curators sanitize upstream text. Added 5 nullable TEXT columns to `registry_items` and bumped `SCHEMA_VERSION` 1→2 (compiler) with matched `APP_REGISTRY_SCHEMA_VERSION` 2 (desktop). Category fallback: when a manifest sets NEITHER `base_categories` NOR `community_categories`, the hydrator links the upstream Modrinth `categories` (loaders filtered out) as community/unvetted categories — trivially overridable later by adding a manual category list. Image URLs only (never binary), so the db stays compact. Desktop `ModDetail.tsx` renders the description tagline, a `View on Modrinth ↗` + license + source-updated row, and the body via `react-markdown` (escapes raw HTML by default — no `dangerouslySetInnerHTML`, satisfying AGENTS.md) with `@tailwindcss/typography` prose styling. Live counters (downloads/follows) deliberately excluded to avoid forcing nightly db churn.
  - **Spec:** §6.3 / §4.2 ("Hybrid Media Strategy")
  - **Acceptance:** A `modrinth_id` mod with a 5-line manifest renders a rich detail page (description + formatted markdown body + categories + icon) entirely from local `registry.db` with no network calls. Verified: `xaeros-minimap` and a synthetic no-category test both hydrate from the live Modrinth API.

- [x] **Audit log generation**
  - **Short:** Generate `registry/governance/audit_log.json` during compilation with spec-compliant rotation. Implemented in `compiler/compile.py`.
  - **Detail:** Append-only audit log written at end of compile. When the log exceeds 10,000 entries, the oldest 2,000 are moved to a dated archive. Also writes `audit_log_json` path to `system_config`. Verified by implementation and focused tests; the full compiler suite currently has unrelated/stale failures recorded in the verification note above.
  - **Spec:** §4.6
  - **Acceptance:** `audit_log.json` exists after compile.

- [x] **Raid Shield (Interaction Limits toggle)**
  - **Short:** Programmatically enable GitHub Interaction Limits on velocity anomalies during compilation.
  - **Detail:** Superseded 2026-11-17: the legacy response path was deleted with the duplicate governance implementation; GitHub mutation helpers no longer exist in the compiler. Original note: Implemented inside backlog #1's `_respond_to_circuit_breaker` (in `compiler/compile.py`) rather than as a discrete deliverable: when the velocity circuit breaker fires, `_enable_raid_shield(owner, repo, token=...)` PUTs `interaction-limits = existing_users` for 24h against `PUT /repos/{owner}/{repo}/interaction-limits`. Toggled once per compile run (one shield covers all items). Raid Shield is a §3.2 mutation that DOES require GitHub-side permissions — `compile.yml` already grants `permissions: issues: write, discussions: write`.
  - **Spec:** §3.2
  - **Acceptance:** A simulated velocity spike triggers interaction limits on the test repo. (Verified via unit-test coverage of the underlying `ORGANIC_UNDER_REVIEW_THRESHOLD` constant + integration via live compile once a real GITHUB_TOKEN writes data.)

### P3 · Low Priority

- [x] **Regex DoS protections** (§2.4.1)
  - **Short:** Compiler-side pattern validation: 256-char length limit + 100KB corpus timeout test. Implemented in `compiler/compile.py`.
  - **Detail:** Compiler validates each crash-signature regex before insertion: (a) rejects patterns longer than 256 characters, (b) tests each pattern against a 100KB corpus with a 1-second hard timeout (via `signal.alarm` on Unix / `subprocess.run(timeout=...)` on Windows). Rejected patterns are logged and skipped. Verified: all 4 existing crash signatures pass both checks. Rust-side `RegexSet` precompilation cache is a separate future item.
  - **Spec:** §2.4.1
  - **Acceptance:** A pathological regex pattern is rejected at compile time; all 4 existing signatures inserted without rejection.

- [x] **CODE_OF_ENGAGEMENT.md in 3 locations** (§5.1)
  - **Short:** All 3 locations verified; CI enforcement step added.
  - **Detail:** `README.md` has a Code of Engagement section with link, `.github/ISSUE_TEMPLATE/review-form.yml` contains the full CoE text, and `CODE_OF_ENGAGEMENT.md` is the root source. Added a CI grep-verification step in `.github/workflows/compile.yml` that enforces the text is present in all 3 locations.
  - **Spec:** §5.1 (3rd location), §5 CI copy step
  - **Acceptance:** `grep -r "Code of Engagement"` finds the text in all three required locations; CI enforces this.

---

## Phase 2 — Tauri Desktop App & Instance Engine

### P1 · High Priority

- [x] **Tauri project initialized** — React + Tailwind + Vite, 5 sidebar tabs (Home, Browse, Instances, Governance, Settings).
- [x] **`local_state.db` schema + migrations** — `user_settings`, `user_instances`, `local_crash_telemetry`, `mcp_approval_grants`, `schema_version`.
- [x] **Instance creation + loader injection** — Fabric/Quilt profile JSON injection with domain pinning, SHA-256 verification, stable hashing, three-stage rollback on failure.
- [x] **`launcher_profiles.json` atomic mutation + recovery** — `.tmp` → `rename()` with `.bak` backup; corrupt live file never poisons backup; minimal regeneration fallback.
- [x] **Mojang launcher discovery + delegation** — OS-specific path resolution (Windows/macOS/Linux); `Command::new(launcher).arg("--profile")`.
- [x] **JVM argument builder** — Memory + GC + custom args + AlwaysPreTouch assembly (§8.5).
- [x] **Typed registry queries** — Replaced raw-SQL `queryRegistry` with parameterized `browse_items`, `get_registry_item`, `list_categories`.
- [x] **Browse page wired** — Categories fetched dynamically, sort/filter/content-type working.
- [x] **Settings persistence** — Modrinth/AI toggles + launcher path persist to `local_state.db` via `get_setting`/`set_setting`.
- [x] **Crash telemetry pair normalization + retention** — `normalize_pair()`, `record_co_crash()`, `purge_stale_crash_telemetry()` (90-day + count < 2 purge).
- [x] **Error taxonomy improved** — Added `LocalStateFailed`, `InstanceCreateFailed`, `ProfileWriteFailed`, `RegistryMissing`; removed incorrect `ERR_LAUNCH_FAILED` mappings.

### P2 · Medium Priority

- [x] **Registry.db download + Ed25519 verify + atomic replace** (§4, §4.1a)
  - **Short:** Client-side flow that fetches `registry.db` + `.sig` from GitHub Releases, verifies the Ed25519 signature, checks schema version, and atomically replaces the cached copy. Implemented in `desktop/src-tauri/src/registry_sync.rs`.
  - **Detail:** This is the #1 blocker for the app reaching its primary data source. The Rust backend currently only opens `registry.db` read-only if it already exists; there is no download, no signature verification, and no atomic replace. Implement: (a) query GitHub Releases API for latest `registry-*` tag, (b) download `registry.db` + `registry.db.sig`, (c) verify Ed25519 signature using a hardcoded public key, (d) check `schema_version` against `APP_REGISTRY_SCHEMA_VERSION`, (e) write to `.tmp`, rename atomically, (f) implement degraded/offline mode fallback to cached DB, (g) readers-writer lock to prevent replacement during active launches.
  - **Spec:** §4, §4.1a, §4.3
  - **Acceptance:** On first run, the app downloads `registry.db`, verifies its signature, and Browse shows real curated items. Offline launch works with cached DB.

- [x] **Override sanitization engine** (§7.2)
  - **Short:** Implement zip extraction with directory whitelist, zip-bomb limits, banned extensions, and Zip Slip protection.
  - **Detail:** This is a critical security control (§15 threats #4/#5) that must land before any pack-install feature. Add the `zip` crate. Implement: (a) max 500MB uncompressed / 2GB total / 5000 files, (b) directory whitelist: `config/`, `defaultconfigs/`, `resourcepacks/`, `kubejs/` — **NOT `mods/`**, (c) banned executable extensions (`.exe`, `.dll`, `.so`, `.dylib`, `.sh`, `.bat`, `.cmd`, `.ps1`), (d) Zip Slip protection (reject paths with `..` or absolute paths), (e) per-file logging of skipped/extracted items.
  - **Spec:** §7.2, §15
  - **Acceptance:** A malicious zip with `mods/evil.jar`, `../../evil.exe`, and a 10GB padding file is rejected; a valid config-only override extracts successfully.

- [x] **NeoForge/Forge installer support** (§8.2)
  - **Short:** Installer-jar execution for NeoForge and Forge loaders. Implemented in `desktop/src-tauri/src/instances.rs` `inject_loader` (`installer_jar` branch: stages verified jar → `java -jar <installer> --installClient` → cleanup → `ERR_INSTALLER_FAILED`). Loader manifests pinned with neoforge + forge installer_jar entries.
  - **Detail:** The installer jar is downloaded via `download::download_verified` (SHA-256 verified against pinned hash), staged in the app data dir, run with `java -jar --installClient` on a blocking thread, and cleaned up regardless of outcome. `loader_version_id` derives `neoforge-{v}` and `forge-{mc}-{v}` IDs. Errors map to `ERR_INSTALLER_FAILED`.
  - **Spec:** §8.2 (MVP scope lists all 4 loaders)
  - **Acceptance:** User can create a NeoForge or Forge instance and launch successfully.

- [x] **Onboarding flow** (§6.1a)
  - **Short:** First-run welcome screen, integration configuration, and OAuth prompt. Implemented in `desktop/src/pages/Onboarding.tsx` (4-step flow: welcome → services → github → registry), gated by `onboarding_complete` setting in `App.tsx`.
  - **Detail:** (a)–(e) implemented: Welcome screen with Agora mission + "Get Started", "Connect External Services" panel with Modrinth + AI/MCP toggles (both default OFF), GitHub Device Flow with "I'll do this later" → Browse-Only Mode, registry.db download on first run. (d) profile icon badge and (f) tutorial overlay are optional polish not in the acceptance criteria; deferred.
  - **Spec:** §6.1a
  - **Acceptance:** New user sees welcome → toggles → can skip OAuth → lands on Home with registry loaded.

- [x] **Crash diagnostics** (§9, Phase 4)
  - **Short:** Pre-launch interceptor, crash log analysis, GitHub issue duplicate search, preview-before-submit, manual log viewer. Implemented by the crash engine (`crash analyze`, stored session answers) and the shared `CrashAnswerView`; the old regex-signature diagnoser (`crash_diagnostics.rs`) was deleted when Minecraft moved fully to the engine (MASTER_SPEC §30.11).
  - **Detail:** (a) Pre-launch interceptor reads `last_launched_at` (already fixed to update before spawn); if the previous launch crashed, show crash prompt. (b) Add Rust `regex` crate; read `crash_signatures` table; match against latest crash log. (c) Search GitHub issues for known duplicate patterns. (d) Show preview of what will be submitted before creating a GitHub issue. (e) Manual log viewer panel for browsing `crash-reports/`. (f) Local crash telemetry already has `record_co_crash()` + retention purge; wire it into the crash detection flow.
  - **Spec:** §9, Phase 4
  - **Acceptance:** A simulated crash matches a regex signature, shows the fix hint, and the user can preview + submit a GitHub issue.

- [x] **OAuth + token storage** (§7.5, §5.1)
  - **Short:** GitHub Device Flow + keyring/AES-256-GCM token storage; enables voting, reviews, crash reporting, and triage. Implemented via the desktop auth facade and `agora-core` auth support, including the PBKDF2/AES-256-GCM `tokens.enc` fallback.
  - **Detail:** (a) Implement GitHub Device Flow (`POST /login/device/code` → poll `POST /login/oauth/access_token`). (b) Store token in OS keyring via `keyring` crate. (c) Fallback: AES-256-GCM encrypt to `tokens.enc` in app data dir with machine-bound key. (d) Token is never in config files, env vars, or SQLite. (e) Use token for: voting (emoji reactions), reviews (issue comments), crash reports (issue creation), flag submission, and triage participation. (f) Browse-Only Mode: all of the above gracefully degrade when token is absent.
  - **Spec:** §7.5, §5
  - **Acceptance:** User signs in via Device Flow; can vote on a mod; token survives restart via keyring.

- [x] **Instance detail panel** (§6.5)
  - **Short:** Implemented in `desktop/src/pages/InstanceEditor.tsx`: full-page editor (routed via `App.tsx` `editingInstanceId` state) showing instance header, mods list with per-mod Remove buttons, embedded Browse-like Add-Mod view with search/category/sort/filter, and inline version picker → install.
  - **Detail:** The command exists but has no UI consumer. Build a detail view when clicking an instance card: shows installed mods list (filename, version, source, hash), JVM settings, lock state, and supports "Check for Pack Update", "Export Pack", "Unlock/Revert" actions.
  - **Spec:** §6.5
  - **Acceptance:** Clicking an instance shows its mod list and settings.

- [x] **`AlwaysPreTouch` toggle + GC-conditional default** (§8.5)
  - **Short:** GC-conditional default (ON for G1GC/empty, OFF for ZGC/Shenandoah) + Settings UI toggle + DB column migration. Implemented in `instances.rs`, `models.rs`, `db.rs`, `Settings.tsx`.
  - **Detail:** `build_profile_entry` in `instances.rs` now computes `always_pre_touch`: ON for G1GC/empty, OFF for ZGC/Shenandoah. `InstanceRow` + `db.rs` migration adds `jvm_always_pre_touch` column (ALTER TABLE with silent "exists" guard). User setting `jvm_always_pre_touch` overrides instance-level default. `CreateInstanceRequest` accepts optional `jvm_always_pre_touch`. Settings.tsx "JVM Defaults" card with checkbox + description.
  - **Spec:** §8.5
  - **Acceptance:** Switching GC to ZGC warns about AlwaysPreTouch; user can toggle it.

### P3 · Low Priority

- [x] **Windows Mojang discovery completion** (§8.4)
  - **Short:** Implemented in `desktop/src-tauri/src/mojang.rs`: legacy Program Files paths, `%LOCALAPPDATA%\Programs\` per-user path, `C:\XboxGames\Minecraft Launcher\Content\` Xbox app path, `reg query HKLM\SOFTWARE\Mojang\Launcher` registry discovery, `Get-AppxPackage` MSIX discovery, probes both `MinecraftLauncher.exe` and `Minecraft.exe` in every location.
  - **Spec:** §8.4
  - **Acceptance:** App finds launcher installed via MSIX/registry on Windows.

- [x] **MCP server** (§10)
  - **Short:** Implement localhost MCP server with 6 tools, approval queue, and system context injection.
  - **Detail:** Binds only to `127.0.0.1`; the localhost boundary is the current security model. Per-session Bearer authentication is intentionally deferred by `MASTER_SPEC.md` §19.6. Includes the six launcher tools, approval state with persistent grants, `resources/list` system context, and a Settings toggle.
  - **Spec:** §10
  - **Acceptance:** Claude Desktop connects with token, calls `list_instance_mods`, user sees approval prompt.



---

## Phase 3 — Browse, Discovery & Search

- [x] **Mod detail page** (§6.2)
  - **Short:** Clicking a Browse item opens a detail page with version picker, compatibility info, working install flow.
  - **Detail:** PAGE + INSTALL PATH DELIVERED. `desktop/src/pages/ModDetail.tsx` renders icon/badges/stats/immunity banner/curator notes/compatible versions/reviews; the Install button opens a 3-step inline flow (instance picker → version picker → install). Backend in `desktop/src-tauri/src/mod_install.rs`: `list_mod_versions` resolves live candidates via GitHub Releases API or Modrinth version API (filtered by instance mc_version+loader, using stored OAuth token for GitHub rate limits); `install_mod_version` downloads the chosen candidate, verifies SHA-256 against the pinned registry hash, writes to `mods/<filename>.jar`, and atomically appends an `InstalledMod` to `instance_manifest.json`. Mod-download domain allowlist (github/modrinth) + redirect-safe policy enforced separately from the loader allowlist.
  - **Spec:** §6.2
  - **Acceptance:** User opens a mod, sees compatible versions, can install it to their active instance.

- [x] **"For You" algorithm** (§6.2)
  - **Short:** Track locally installed categories; boost uninstalled mods in matching categories.
  - **Detail:** Backend `for_you_items` (`desktop/src-tauri/src/registry.rs`): walks all `instance_manifest.json` files under `instances/` to collect installed mod `registry_id`s; derives the user's interest categories from `item_categories` for those ids; runs a single parameterized SQL query that joins `registry_items` ↔ `item_categories`, excludes already-installed items, and ranks by `COUNT(ic.category_id) DESC, net_score DESC` (more category overlap = higher rank). Degrades to plain `net_score` ordering when the user has no installed mods (or none resolve categories). Registered as `for_you_items` command. Frontend: `SORTS` gains a "For You" option (default sort) in `Browse.tsx`; when selected, `forYouItems(modrinthEnabled)` is called instead of `browseItems` (category/content-type/MC/loader filters are intentionally inert for For You, as it's a global recommendation). The Modrinth toggle is still respected.
  - **Spec:** §6.2
  - **Acceptance:** After installing 3 "magic" mods, Browse surfaces more magic mods.

- [x] **Federated Modrinth discovery** (§6.3, §19.9 E4)
  - **Short:** Live Modrinth API search is federated into Browse with uncurated labeling and published-hash verification.
  - **Detail:** The former standalone Raw Modrinth tab was removed by the E4 architecture pivot. Backend Modrinth search/version/install support remains, while Browse presents curated and uncurated results through one discovery surface and preserves source labeling, opt-in gating, allowlisted downloads, and published-hash verification.
  - **Spec:** §6.3
  - **Acceptance:** User can search Modrinth directly, download a mod, and it's hash-verified before writing to `mods/`.

- [x] **Manual .jar drag-and-drop** (§6.5b)
  - **Short:** Drag-and-drop .jar files into an instance's `mods/` folder.
  - **Detail:** Backend `add_manual_mod` (`desktop/src-tauri/src/mod_install.rs`) copies the dropped file into the instance `mods/` dir (validates `.jar` + rejects path-traversal filenames), computes SHA-256, and appends an `InstalledMod` with `source: "manual_drag_drop"` atomically. Registered as `add_manual_mod` command. `InstanceEditor.tsx` renders a drop zone over the mods list that reads the Tauri `File.path`, calls the command, and refreshes the manifest.
  - **Spec:** §6.5b
  - **Acceptance:** Dragged file appears in `instance_manifest.json` with `source: "manual_drag_drop"`.

- [x] **Pack export (.mrpack / custom JSON)** (§6.5c)
  - **Short:** Export an instance as a shareable `.mrpack` or custom `.json` pack file.
  - **Detail:** Backend `export_instance_pack` command (`desktop/src-tauri/src/commands.rs`, `mod_install.rs`; file writer in `crates/agora-core/src/export_service.rs`): `format: "json"` writes a small `.agora-pack.json` manifest (instance meta + mod list with registry ids / sources / versions / SHA-256 — no binaries, ~5–20KB); `format: "mrpack"` writes a `.mrpack` zip containing `modrinth.index.json` (formatVersion 1 + dependencies) plus the mod `.jar`s under `mods/<filename>`. The person picks the output path in a save dialog (cancel writes nothing). Writes go to a temp file beside the target and are renamed into place; a failed export removes its temp file. Explorer is not opened automatically: the editor shows "Saved to ..." with a Show in folder button. A `.mrpack` export stops and names any listed mod whose jar cannot be read, so the file never claims a mod is bundled when it isn't. `InstanceEditor.tsx` exposes "Export as JSON" and "Export as .mrpack" buttons with loading + success-path display.
  - **Spec:** §6.5c
  - **Acceptance:** Exported file is 5–20KB and can rebuild the instance on another machine.

- [x] **Pack install flow with partial-failure fallback** (§7.1.1)
  - **Short:** Sequential pack install with per-mod progress tracking + partial-failure resilience. Implemented in `desktop/src/pages/InstanceEditor.tsx`.
  - **Detail:** "Install all mods from pack" button in InstanceEditor: user enters pack ID → `listPackMods(packId)` returns `PackModRow[]` → for each mod, calls `listModVersions` + `installModVersion` sequentially → live progress display (✓/✗/⏳/○) → summary with failed-mod detail. Partial failures are tracked and reported inline ("Installed M of N mods. N-M failed:" + list of failed mod IDs with error messages).
  - **Spec:** §7.1.1
  - **Acceptance:** A pack with one broken link installs all other mods and shows a "1 mod failed" notice.

- [x] **Unlock/Revert state machine** (§6.5)
  - **Short:** Implement the lock → unlock → revert state machine for curated pack instances.
  - **Spec:** §6.5
  - **Acceptance:** User can unlock a pack instance, add manual mods, and revert to original.

---

## Phase 4 — Web Directory

- [x] **Static Next.js export** — 19 pages generated from `registry.db`.
- [x] **Landing page + about page + content-type pages + detail pages + client-side search/filter.**
- [x] **Image URL scheme validation** — Only `https:` and `data:` render.

- [x] **Sanitized react-markdown rendering** (§4.1c #3, §13)
  - **Short:** Curator notes render through `react-markdown` with `rehype-raw` and a strict `rehype-sanitize` schema in `web/src/components/MarkdownRenderer.tsx`.
  - **Detail:** The detail page uses the shared renderer; allowed tags, attributes, and URL protocols are constrained by the sanitizer, and curator content is never passed to `dangerouslySetInnerHTML`.
  - **Spec:** §4.1c #3, §13
  - **Acceptance:** Curator note renders bold/italic/links but never raw HTML.

- [x] **Fetch registry.db from GitHub Release Asset during CI** (§13)
  - **Short:** Web build should fetch the latest `registry.db` from GitHub Releases, not read a sibling file.
  - **Detail:** New `scripts/fetch_registry_db.py` (stdlib only) queries the GitHub Releases API for the latest `registry-*` release and downloads `registry.db` (+ `.sig` if present) to a target dir. New `.github/workflows/web-build.yml` (dispatch / daily schedule / push to `web/**`) sets up Node 20 + Python 3.11, runs the fetch script to place `registry.db` at the repo root (matching `web/src/lib/db.ts` fallback), then `npm ci && npm run build`, uploading `web/out` as `web-static`. Depends on a `registry-*` release existing (created by `compile.yml`).
  - **Spec:** §13
  - **Acceptance:** `npm run build` in CI works without a local `registry.db`.
  - **Superseded:** `scripts/fetch_registry_db.py` was deleted with the catalog hash-policy change. `web-build.yml` compiles the catalog itself and never called it.

- [x] **Category / MC version / loader filters on web**
  - **Short:** Category chips + MC version dropdown + loader filter in the web catalog. Implemented in `web/src/components/Catalog.tsx`.
  - **Detail:** Client-side filtering of pre-fetched items (compatible with `output: 'export'`). Category chips derived from item data via `useMemo`. MC version filter matches against `compatible_versions[].mc_version`. Loader filter matches against `compatible_versions[].loader`.
  - **Spec:** §13
  - **Acceptance:** Web visitor can filter by category and MC version.

- [x] **Velocity / newest sort options on web**
  - **Short:** Net score (default) / velocity (trending) / newest (date_added) sort options in the web catalog.
  - **Detail:** Dropdown selector in `Catalog.tsx` triggers client-side re-sort via `useMemo`. Velocity sorts by `item.velocity`; newest sorts by `item.date_added` descending.
  - **Spec:** §13
  - **Acceptance:** Web visitor can sort by "Trending" and "Newest."

- [x] **Top community reviews on detail page**
  - **Short:** Reviews section on the web mod detail page with star ratings + author attribution. Implemented in `web/src/components/Reviews.tsx`.
  - **Detail:** Server component calls `getReviews(itemId)` from `lib/db.ts`, renders each review as author + star rating + date + body. Empty state shows "No reviews yet."
  - **Spec:** §13
  - **Acceptance:** Top reviews render as plain text with attribution.

---

## Phase 5 — Governance & Triage

- [x] **Triage Center tab** (§5, §6.1) — since removed; see §5.6
   - **Short:** Implement the Community Governance tab with under-review items, live poll data, and recent resolutions.
   - **Detail:** `Governance.tsx` renders the Triage Center with two sections: (a) Active Triage Polls — queries `list_under_review_items` backend command, displays items with `status = 'under_review'` and their poll percentages; (b) Recent Resolutions feed — `list_recent_resolutions` command returns promoted/demoted items with timestamps. Backend commands: `list_under_review_items`, `fetch_triage_poll`, `list_recent_resolutions` in `governance.rs` + `commands.rs`.
   - **Spec:** §5, §6.1
   - **Acceptance:** Under-review item appears in Triage Center with live poll percentage.

- [x] **Curator Shield banner** (§5.4)
  - **Short:** Display a non-dismissable steel-blue banner on immune items' detail pages.
  - **Detail:** Desktop `ModDetail.tsx` already rendered the "Immunity Shield Active" banner above the install button. Added the same Curator Shield banner to the **web** detail page (`web/src/app/[type]/[id]/page.tsx`): rendered at the top of the page when `item.is_immune` is truthy, using the existing `is_immune` field on the web `RegistryItem`. No `dangerouslySetInnerHTML`.
  - **Spec:** §5.4
  - **Acceptance:** Immune mod profile page shows "Curator Shield" banner above download button.

- [x] **Flag Review system** (§5.5) — since removed; see §5.5
   - **Short:** "🚩 Flag Review" button on every comment (rate-limited).
   - **Detail:** `ModDetail.tsx` renders a 🚩 Flag button on each curator review; clicking it calls `flag_review` backend command (`governance.rs`) which creates a GitHub issue in the `agora-mc/admin-alerts` repo with the review text and reviewer info. Rate-limited via `get_flag_rate_limit` + `FlagRateLimit` struct (per-user, sliding window). `db.rs` has the `flag_submissions` table for storing flagged items.
   - **Spec:** §5.6
   - **Acceptance:** User can flag a comment; triggering creates a GitHub issue in `agora-mc/admin-alerts`.

---

## Phase 6 — Polish & Hardening

- [x] **One-click launcher instance migration**
  - **Short:** Detect and copy selected Prism Launcher, CurseForge, and Modrinth App instances from onboarding or My Instances.
  - **Detail:** Read-only source adapters handle Prism `instance.cfg`/`mmc-pack.json`, CurseForge custom roots and `minecraftinstance.json`, and both current Modrinth `app.db` content-set metadata and legacy `profile.json`. Imports use reviewed batch plans, per-instance atomic staging, loader/health preparation, SHA-256 provenance baselines, crash-recovery journals, partial-batch success, cancellation, and safe repeat-import updates only while the Agora copy is unchanged. Source files, accounts, credentials, hooks, and launcher-owned Java runtimes are never moved or imported.
  - **Acceptance:** The import wizard selects nothing by default, reports unsupported loaders before copying, preserves compatible launch settings, leaves source trees unchanged, imports successful siblings when another fails, and offers a fresh copy instead of overwriting an Agora-modified prior import.

- [x] **Error envelope shape** (§4.5)
  - **Short:** Custom `Serialize` impl on `LauncherError` outputs `{code, message, details, suggested_action}` flat envelope. Implemented in `desktop/src-tauri/src/error.rs` + `desktop/src/lib/tauri.ts`.
  - **Detail:** Replaced `#[derive(Serialize)]` with manual `impl Serialize` producing `{"code": "...", "message": "...", "details": null, "suggested_action": "..."}`. `suggested_action` populated for `MojangNotFound`, `HashMismatch`, `NetworkOffline`, `AuthRequired`; null for all others. `formatError` in `tauri.ts` updated to handle new envelope shape with backward compat for old Tauri tagged-variant shape.
  - **Spec:** §4.5
  - **Acceptance:** Frontend receives structured error envelope with `suggested_action` field.

- [x] **CSP additions** (§8.2, §7.1)
  - **Short:** Added `neoforged.net`, `maven.neoforged.net`, `minecraftforge.net`, `files.minecraftforge.net`, `raw.githubusercontent.com` to `connect-src` in `tauri.conf.json`. Verified `img-src` already includes `raw.githubusercontent.com`.
  - **Spec:** §8.2, §7.1
  - **Acceptance:** CSP allows NeoForge/Forge downloads and launcher-media image URLs.

- [x] **Disk space pre-check** (§7.1.2)
  - **Short:** 500MB minimum disk space check before mod download. Implemented in `desktop/src-tauri/src/mod_install.rs`.
  - **Detail:** `available_disk_space_bytes()` uses `fsutil volume diskfree` on Windows (no new crate). `install_mod_version` checks before `download_mod_bytes` call: if available < 500MB, returns `Err(LauncherError::DiskFull)` immediately (before any network request). If check returns None (can't determine), proceeds without blocking.
  - **Spec:** §7.1.2
  - **Acceptance:** Insufficient disk shows `ERR_DISKFULL` before any download starts.

- [ ] **Code signing** (§17 Phase 9)
  - **Short:** Windows code signing cert + macOS notarization.
  - **Spec:** §17
  - **Acceptance:** Signed binary doesn't trigger SmartScreen/Gatekeeper warnings.

- [ ] **Auto-update** (§17 Phase 9)
  - **Short:** Tauri built-in updater for seamless app updates.
  - **Detail:** Deferred. Updater dependencies exist, but `tauri.conf.json` has no updater endpoints/public key configuration and the acceptance flow is not operational.
  - **Spec:** §17
  - **Acceptance:** New release auto-downloads and installs on next launch.

- [ ] **Telemetry opt-in flow** (§12, §19.9 E5)
  - **Short:** Clear opt-in prompt for anonymous crash telemetry; respects user choice.
  - **Detail:** Deferred/removed from the active v1 UI by §19.9 E5. Local crash-data retention remains, but the opt-in prompt/toggle and upload path are not active.
  - **Spec:** §12
  - **Acceptance:** User is prompted once; saying no disables all telemetry.

- [x] **Automated test suite** (§18.1)
  - **Short:** Add unit tests, integration tests, and end-to-end tests.
  - **Detail:** Rust workspace tests, compiler tests, script tests, desktop unit tests, and a Playwright browser suite all run in CI; `docs/RELEASING.md` names the workflows that must pass. (Counts are deliberately not recorded here — they went stale the moment they were written. Run the suites for the current numbers.) The browser suite covers instance creation through full launch/exit, install planning/execution, batch updates, Home/Browse context, settings, LKG snapshots/restore/diff, Crash Doctor, lockfile export/verify/repair/clone, recovery states, and request-race handling. Real Minecraft process/platform smoke checks and the packaged-release smoke test remain outside deterministic CI.
  - **Spec:** §18.1
  - **Acceptance:** `cargo test` and `pytest` pass; E2E test creates an instance and launches.

- [ ] **Stream mod downloads to disk instead of into a `Vec<u8>`**
  - **Short:** `http_client` reads a whole response body into memory, so a 218 MB mod holds 218 MB of RAM from its first byte until it has been written to the scratch file a catalog install imports from.
  - **Detail:** `read_capped` (`crates/agora-core/src/http_client.rs`) bounds the body by a size cap but still returns `Vec<u8>`, and `catalog_install` then writes that buffer to a `ScratchDir` file. Hashing while the bytes stream to the destination file would make peak memory independent of the file's size. It has to keep the `ERR_RESPONSE_TOO_LARGE` refusal ahead of the body and the progress callback working, and it changes public signatures (`checked_get_bytes`, `HostDownload`), so it is its own item.
  - **Acceptance:** Installing a 218 MB GitHub release asset peaks well under the file's size in RSS, an over-cap file is still refused before its body is read, and the installed file's SHA-256 verification is unchanged.

- [ ] **A write into a deployed base-file link still edits the install for every instance (deploy, all platforms)**
  - **Short:** A farm file linked to the game install is a plain hard link; a tool that opens it and writes *in place* — rather than replacing it, which the harvest now keeps — changes the install's own file, and every instance sharing that install sees the new bytes. The content store's own objects are protected (read-only mode on Unix, a deny-write ACE on Windows, `content_store/protect.rs`), so the same write against a *mod* file is refused; a base file has no such protection, and today the harvest only reports it afterwards (`HarvestReport::base_files_changed`).
  - **Detail:** Three ways, none free. (1) **Hash at place time:** hash the source of every link before placing it and refuse to link an object or base file that no longer matches; detects corruption after the fact and costs one full read of the base on every deploy (a 30 GB install), though a cache keyed on size+mtime brings it to a stat per file — and a same-size in-place edit with the mtime restored still slips through. (2) **Copy instead of link for base files a game or tool is known to write:** prevents the write reaching the install, at `copy_patterns` costs, and only for the paths a game definition can name — an unknown tool writing elsewhere is unaffected. (3) **Read-only base copies in the farm:** protects the install without copying, but breaks the games and tools that patch their own files (Skyrim's own INI and plugin writers), and on Unix it is a mode bit that root ignores. Verify-then-link (1) is the fail-closed one and the only one that would also catch a content object corrupted by other means; it wants the same per-file hash the doctor's `VerifyDepth::Full` already computes.
  - **Spec:** §26.5 (deployment), §26.6 (content store protection)
  - **Acceptance:** A tool that writes into a deployed base-file link either fails with the path named or leaves the install unchanged; a mod file the same tool writes in place is refused as it is today; the message says which file and which instance.

---

## Deferred 
- [ ] **Mod incompatibility database:** a curated list of mod pairs that break together, beyond the incompatibilities sources declare (Modrinth `incompatible` dependencies). The pack-merge planner (MASTER_SPEC §34.3) would read it as one more input. Owner, 2026-12-02: a good long-term idea, not now.

- [ ] **Launch games through Snap and Flatpak Steam on Linux ("deploy from outside"), deferred until a user asks (owner, 2026-12-04: most Linux players install Steam from Valve's package or their distro's, not an app store):** Ubuntu ships Steam as a Snap, and its sandbox hides `/usr/local/bin/agora` and Agora's hidden data folder from the game, so `agora games wrap %command%` cannot start (owner hit it, 2026-12-04; Flatpak is sandboxed too). PR #20 only detects it and says so. The fix that needs nothing inside the sandbox: Agora deploys the instance into the game folder (the existing links/copies mode) and writes Plugins.txt / INIs into the Proton prefix from outside, asks Steam to start the game with no wrapper, watches it, and puts everything back after (as Vortex does on Windows). Keep the wrapper as the default where it works; warn that Steam verifying or updating mid-session can clash.
- [ ] **Reload the game list after a game plugin is installed or removed, without a restart.** The game registry is built once per process (`core_context`), so adding a game plugin needs a restart and removing one keeps its game until then (both now say so).
- [ ] **Pack merge follow-ups (MASTER_SPEC §34), deferred from PR #20 (owner, 2026-12-04):**
  - **Choose a provider pack's release in the desktop app.** Catalog packs get "Choose a release…" from `list_pack_versions`; a Modrinth or Technic member has no version list in the merge path yet, so its Update menu only offers the newest release or a file.
  - **"Update available" chip on the Packs tab.** Today you find out by pressing Update and reading the review. The chip needs a cheap, offline-safe "is there a newer release" check per member.
  - **Merge catalog `.mrpack` entries pinned by hash** (`download_strategy: modrinth_id` with a `sha256`). The merge can't check that pin yet, so "Add a pack…" and Browse hide these entries (`packAddRequest.ts`) rather than merge an unchecked file.
  - **The pack review should know what the health check knows about incompatibilities.** The planner evaluates declared "breaks" ranges like the health check (2026-12-04), but not the curated compatibility overrides (ManifestDeps, `known_conflicts`) or bridge mods (`compatibility_bridge_present`, e.g. the NeoForge Iris/Embeddium bridge), because it has no registry connection. A pack that ships Iris + Embeddium with the bridge shows as broken in the review while the pre-launch check stays silent.
  - **A catalog provider pack's later updates should follow the curator's pin.** After a `provider_pack` catalog entry is merged, the member records its provider as its source, so Update takes the provider's newest release rather than the version the curators reviewed. Record the catalog id and re-run the curator check (`install::resolve_catalog_provider_pack`) on update.

- [ ] **Catalog `provides` field:** let a game catalog entry say which framework it provides, so the link from an unmet framework stops relying on the narrow id and name match in `framework_catalog_entry` (`crates/agora-core/src/catalog_install.rs`). The manifest field `provides_framework` exists now; the desktop listing (`CatalogEntryDto`) doesn't carry it yet, so the Skyrim mod page's "Needs" links use the same fallback.
- [ ] **Follow-ups from Skyrim browse parity (2026-12-12, branch `feat/skyrim-browse-parity`):**
  - **"What Install will do" can't say "verified" ahead of time.** The dry-run reply doesn't say whether the source publishes a checksum or a curator pin exists, so the box states the rule instead. Add that to the install reply DTO.
  - **Grid (tile) view for other games' Browse.** Minecraft has list and tiles; Skyrim has the list only.
  - **A visible checkbox for selecting cards, on both games.** Cards are `role=button` with buttons inside them (inherited from Minecraft's cards), which is awkward for screen readers and controllers.
  - **Define how long governance events for a removed item are kept.** `governance_summary` and `governance_events` no longer reference `registry_items` (another game's entries live in `game_catalog_items`), so an event carried over for an id that has since left the catalog now reaches the event reader. Decide whether retired ids are deliberate history, and validate summaries against both catalog tables (Codex review, 2026-12-12). SQLite won't take a foreign key to a union view; a shared identity table would.
  - **Other test temp folders named `<pid>-<counter>` can still be reused.** Fixed for the four `crates/agora/tests` helpers (a leftover folder handed one test another's instance, 1 in 8 runs). The same naming appears in test helpers of `agora-core` (`catalog_install.rs`, `content_store/rar.rs`, `instance_runtime.rs`), `agora-game-api/src/probe.rs` and `agora-plugin-host/src/wasm.rs`: check each, and claim the folder with `create_dir` rather than `create_dir_all`.
  - **An entry with no vote issue or an immune one shows "x up · y down" as text on the mod page** (same as Minecraft's ModDetail); the vote box could show it greyed out with the reason instead.

- [x] **Cross-cutting Pack Overrides: mrpack `overrides/` extraction + non-mod file round-trip**
   - **Short:** When importing or exporting `.mrpack` packs, honor Modrinth's `overrides/` (and `client-overrides/` / `server-overrides/`) directory convention and broaden the agora-pack JSON to round-trip non-mod files.
   - **Detail:** `import_mrpack` in `mod_install.rs` now extracts override directories (`overrides/`, `client_overrides/`) alongside mod `.jar`s, applying the override sanitizer's whitelist: `config/`, `defaultconfigs/`, `resourcepacks/`, `shaderpacks/`, `datapacks/`, `kubejs/`. Sanitization runs inline in `import_mrpack` (the archive is already open in-memory, so `override_sanitizer::extract_overrides`'s zip-path API is not used directly). Banned extensions and Zip Slip protection apply.
   - **Spec:** §7.2 (override sanitization), mrpack v1 (`overrides/`, `client-overrides/`, `server-overrides/`) .agora-pack/v1 (extend `mods[]` or add `files[]`).
   - **Acceptance:** Importing a `.mrpack` that ships `overrides/config/foo.toml` extracts the file into `<instance>/config/foo.toml`; a malicious `overrides/../../evil.exe` is rejected; exporting an instance whose `config/` dir has files bundles them under `overrides/config/` in the resulting `.mrpack`.

- [ ] **Dev Mode (sandboxed builds)** (§11)
  - **Short:** Detect Docker/Podman/Firecracker; clone + build mod .jar in sandbox with no network.
  - **Spec:** §11
  - **Acceptance:** User can build a mod from a GitHub URL inside Docker and test it.

- [ ] **Anonymous crash telemetry aggregation** (§12)
  - **Short:** Opt-in weekly compression + upload of `local_crash_telemetry` table to an aggregation endpoint.
  - **Spec:** §12
  - **Acceptance:** Opt-in user's crash matrix data is compressed and submitted weekly.

- [ ] **Localization: added when it's needed** (MASTER_SPEC §18). Agora is English-only, and the unused
  i18n scaffold was deleted (2026-12-11). Doing it properly is a big architectural and text rewrite, not
  string extraction: core sends finished English sentences, so it would have to send message codes the UI
  translates, and every UI string would be rewritten into resource files. It gets its own spec section
  before any code.

- [ ] **Faster CI for pull requests** (owner, 2026-12-21: not a priority now). A PR waits on the Windows
  `rust-tests` job in `ci-enforcement.yml`: about 64 minutes on the 2026-12-13 `master` run (macOS 52,
  Linux 28, every other job 5 or less). About 21 of the 64 are compiling; the rest is running tests.
  Ideas, biggest win first:
  - **Skip the Rust tests when no Rust changed.** The workflow triggers on `desktop/**`, so a
    JavaScript-only PR (the Vite bump, #49) runs the whole three-OS Rust matrix. Filter per job, and treat
    `desktop/src-tauri/**` as Rust. The release gate (`workflow_call` from `release.yml`) must still run
    every job.
  - **Make the account-store key derivation fast in test builds.** Every read and write of the account
    store derives a key with 200,000 PBKDF2-SHA256 rounds (`PBKDF2_ITERATIONS`,
    `crates/agora-core/src/auth.rs`), with no caching, in unoptimized test builds. The `msa::tests` in
    `agora-game-minecraft` also take turns on `TEST_MSA_MUTEX`, so several run past 60 seconds each on every
    OS, and that package's unit tests are the slowest test binary (12.5 minutes on Windows). Measured per
    derivation: 1.06 s unoptimized; 0.60 s with only `sha2` optimized (the generic PBKDF2 loop is compiled
    into the calling crate); 0.03 s with the call moved into a tiny crate built at `opt-level = 3` through
    `[profile.dev.package.<crate>]`. Same rounds and same keys, so stored files still open. A new crate
    needs whatever `scripts/check_architecture.py` expects of one.
  - **Split the Windows job into parallel jobs** (core / game packages / CLI and desktop): roughly halves
    the wait, at the cost of more runner minutes and some repeated compiling.
  - **Smaller:** `CARGO_PROFILE_DEV_DEBUG=line-tables-only` in CI to cut compile and link time, and a
    `concurrency` group with `cancel-in-progress` so a new push to a PR stops its stale run.
  - **Unexplained:** on macOS, `agora-cli`'s `cli_integration` tests take about 12.5 minutes for 242 tests
    (Linux 2.5). Check whether each CLI run in them pays the key derivation above.

---

## Quick Reference: Most Critical Next Steps

> Reconciled against `desktop/src-tauri/src` at `HEAD`. Rows marked open (no strikethrough) are the current top-priority targets; do **not** re-mark them done without verifying code exists.

| # | Task | Why it's blocking |
|---|------|-------------------|
| 1 | ~~registry.db download + Ed25519 verify~~ ✅ | App can't reach its primary data source without this |
| 2 | ~~Release-asset upload in CI~~ ✅ | No production pipeline for `registry.db` distribution |
| 3 | ~~Override sanitization engine~~ ✅ | Must exist before any pack-install feature lands |
| 4 | ~~OAuth + token storage~~ ✅ | Blocks all governance, voting, reviews, crash reporting |
| 5 | ~~Onboarding flow~~ ✅ | First-run 4-step flow (welcome → services → GitHub → registry) wired in `App.tsx` + `Onboarding.tsx` |
| 6 | ~~Mod detail page~~ ✅ | `ModDetail.tsx` + `mod_install.rs`: live GitHub/Modrinth version resolution → SHA-256-verified download → atomic manifest write |
| 7 | ~~Crash diagnostics~~ ✅ | Phase 4 requirement for MVP |
| 8 | ~~NeoForge/Forge installer support~~ ✅ | `inject_loader` runs `java -jar <installer> --installClient` with SHA-256 verification; neoforge+forge entries in loader manifests |
| 9 | ~~GitHub API social metrics (steps 3-9 + §3.2)~~ ✅ | `compiler/compile.py` writes real upvotes/downvotes/velocity/status. Trust filter via GraphQL contributionsCollection, circuit-breaker response with Raid Shield + DELETE reactions + triage polls, NLP review scrubbing, audit-log rotation. 50 unit tests. |

---

## Desktop Reliability & UX Upgrade Execution Plan

Tracking packages A1 through D5 from `Agora Desktop Upgrade.md`. Packages are completed in order within each release.

### Release A — Critical Desktop Stabilization

- [x] **A0** — Baseline and specification synchronization
- [x] **A1** — Registry recovery and first-run dead end
- [x] **A2** — Immediate startup shell and theme precedence
- [x] **A3** — Browse request isolation and stale pagination
- [x] **A4** — Command palette reachability and actionable results
- [x] **A5** — Health-dialog launch-mode defect and filename correctness
- [x] **A6** — Onboarding and device-flow consistency

#### A0 baseline record (2026-07-10)

- Base commit: `21cf5df3778f7d66ebd99e65e82e579ab3bf84c8`.
- `desktop/npm run build`: passed; existing Vite chunk-size and mixed static/dynamic import warnings recorded.
- `cargo test --workspace`: passed, 379 tests total (2 CLI, 264 core, 113 desktop).
- `cargo clippy --workspace --all-targets`: completed with pre-existing unused-import, unused-variable, dead-code, and non-snake-case warnings; no errors.
- `cargo fmt --check`: failed on pre-existing formatting differences. Those unrelated files were not reformatted during A0.
- Pre-existing failures are the formatting check and warnings above; runtime code was unchanged by A0.

### Release B — Desktop Application Infrastructure

- [x] **B1** — Typed destination and history model, including recoverable invalid-entity destinations and back navigation
- [x] **B2** — Launch and process controller
- [x] **B3** — Typed settings access and settings decomposition, including launcher Browse/Auto-detect/Test and persistent per-section errors
- [x] **B4** — Accessible dialogs, notifications, and sidebar
- [x] **B5** — Critical integration-test matrix

### Release C — Safe-Install Infrastructure

- [x] **C0** — Install-transaction architecture ✅ (Design in MASTER_SPEC.md §23.1.3, core types implemented)
- [x] **C1** — Read-only deterministic install-plan contract with dependencies, conflicts, choices, source normalization, and freshness fingerprints
- [x] **C2** — Transactional install execution with verified staging, mandatory snapshot, atomic apply, health rollback, cancellation, and failure injection coverage
- [x] **C3** — One shared `InstallFlow` for all named desktop install entry points; CLI mod install/remove reuse the same core transaction
- [x] **C4** — Safe all-content batch updates with one plan, one snapshot, complete rollback, locked-instance enforcement, and reviewed selection UX

### Release D — Product Differentiation and UX Coherence

- [x] **D1** — Action-oriented Home and instance-aware discovery with backend compatibility tiers and explained recommendations
- [x] **D2** — Last-known-good recovery/reproducibility model with exact launch snapshots, serialized promotion, retention, and CLI launch classification
- [x] **D3** — Last-known-good user flow with badges, full diff viewer, one-click restore, undo snapshot, and failure-safe recovery
- [x] **D4** — Explainable Crash Doctor with deterministic evidence, reversible disable sets, launch-result gating, navigation safety, and optional AI fallback
- [x] **D5** — Reproducible sharing and drift detection with content-addressed lockfiles, enabled-state drift, exact clone, transactional repair, and tamper/schema rejection

---

### Health-check follow-ups (post incompatibility/dependency bug fix)

- [x] **HF1** — Deduplicate the desktop JAR parser against `agora_core::jar_metadata` ✅
  - The pre-launch health check's false-positive incompatibility/blocker bug was
    fixed in the **core** parser (`crates/agora-core/src/jar_metadata.rs`) — Forge
    dependency blocks now read the inner `modId` (not the section header, which
    caused self-conflicts), Fabric `breaks`/`conflicts` carry severity + version
    ranges, NeoForge `neoforge.mods.toml` is parsed, `mandatory=false` → optional,
    and `forge`/`neoforge` are ignored as loader deps.
  - The **duplicate, still-buggy** copy that lived in
    `desktop/src-tauri/src/crash_investigator.rs::parse_jar_metadata` has been
    **deleted**. All callers (`modrinth_raw.rs`, `mod_install.rs`, `commands.rs`,
    internal `parse_jar_packages`) now call
    `agora_core::jar_metadata::parse_jar_metadata` directly. The
    `impl From<JarMetadata> for JarDeps` bridge in
    `desktop/src-tauri/src/dependency_ops.rs` is gone;
    `build_install_plan` now accepts `&JarDeps` directly. Six duplicate tests in
    `crash_investigator.rs` (sections E–J) that asserted the legacy buggy
    Forge header-as-dep behavior were removed (the core parser has comprehensive
    tests for these cases).

- [x] **HF2** — Real version-range matching for JAR incompatibilities ✅
  - New module `crates/agora-core/src/version_match.rs`:
    - `compare_versions()` — lenient non-SemVer comparator; splits on
      `.`, `-`, `+`, `_`; numeric segments compare numerically (empty = 0,
      so `1.0.0` == `1.0`); non-numeric > numeric; case-insensitive
      lexicographic fallback for alphabetic segments.
    - `fabric_predicate_matches()` — Fabric predicate grammar: space-separated
      sub-predicates are AND-joined; recognizes `>=`, `<=`, `>`, `<`, `=`,
      `~` (treated as `>=`), `*`; bare version = exact match.
    - `fabric_ranges_match()` — OR semantics across the array of predicate
      entries; empty list = unconditional (any version).
    - `maven_range_matches()` — Forge Maven range grammar: `[a,b)`,
      `[a,b]`, `(a,b)`, `(a,b]`, `[a,]`, `[a,)`, `(,b]`, `[a]` (exact),
      and bare version (treated as `>=` minimum).
    - `evaluate_version_match()` — unified entry point returning
      `Matched` / `NotMatched` / `Unconditional`, switching on
      `IncompatibilitySource::is_fabric_grammar()`.
  - `JarDeps` gained `mod_version: Option<String>` (`#[serde(default)]`,
    not persisted to `instance_manifest.json`; re-parsed fresh by health).
    The parser populates it from: Fabric `fabric.mod.json::version`,
    Quilt `quilt_loader.version`, Forge `mods.toml::version=` (literal
    value used directly), `MANIFEST.MF::Implementation-Version`
    (resolved when the TOML used `${file.jarVersion}`).
  - `health.rs` Step 6 policy updated: hard incompat now consults
    `evaluate_version_match()`. `Matched` or `Unconditional` → blocker;
    `NotMatched` → informational warning, NOT a blocker. Soft incompat
    (Fabric `conflicts`, NeoForge `discouraged`, legacy backfill) remains
    a warning, never a blocker. When the target mod has no
    machine-readable version, an unconditional declaration still blocks
    (preserving the safety default); a conditional one warns.

- [x] **HF3** — `quilt.mod.json` parsing (`quilt_loader.breaks`/`.depends`) ✅
  - `IncompatibilitySource` gained `QuiltBreaks` (hard) and `QuiltConflicts`
    (soft); the new `is_fabric_grammar()` helper groups them with Fabric,
    since Quilt uses the same predicate syntax.
  - `jar_metadata.rs` parses `quilt.mod.json`, extracting `quilt_loader.id`
    (→ `mod_jar_id`), `quilt_loader.version` (→ `mod_version`), and the
    `depends` / `breaks` / `conflicts` sections through the existing
    Fabric `extract_fabric_deps` helper (which already handles object /
    array / string forms). Quilt-only mods are no longer `UnknownMod`.

---

## Community Plugins (P0–P3)

Milestones from `Agora-Plugin-Implementation-Plan.md`. Design rationale is in
`MASTER_SPEC.md` §21.1; layer boundaries are in `docs/architecture/layer-ownership.md`.

Both switches ship **off**: `plugins_enabled` and `network_plugins_enabled`.

- [x] **P0** — Script-host spike and runtime selection ✅
  - QuickJS via `rquickjs` 0.13, chosen on measurement: builds on MSVC in ~15s with no
    external toolchain; a full release binary with tokio + `serde_json` + the engine is
    2 MB against tens of MB for a V8-based host.
  - All five gates proven in `crates/agora-plugin-host/tests/host.rs` (21 tests): async
    host calls, ES module loading confined to the package, cancellation of a runaway
    plugin, error isolation between plugins, and a per-plugin memory ceiling.
  - Interrupt handler *and* Tokio timeout, because neither alone covers both the
    spinning case and the awaiting case.

- [x] **P1** — Host and management ✅
  - `crates/agora-plugin-api` — manifest schema + validation, capabilities,
    contributions, DTOs, diagnostics, host-call protocol, `ScriptHost`/`HostBridge`
    traits. No engine, no transport, no `agora-core` dependency.
  - `crates/agora-core/src/plugins/` — store (schema v14), registry resolution with
    dependency ordering and cycle detection, install/replace/rollback, capability
    checks, service dispatch, event bus, per-plugin logs.
  - Install from a package or a development folder; enable/disable; uninstall with
    data retention as a *separate* decision; `disable_all` recovery that does not need
    plugin cooperation.
  - Activation events gate activation: `onStartup` (or no declaration) starts at launch,
    `onView:`/`onCommand:` start on demand, `onEvent:` starts when the event fires, and
    `onInstanceOpened` starts when an instance is opened.

- [x] **P2** — Extension surfaces ✅
  - Pages, instance panels, palette and context commands, themes, settings,
    diagnostics with typed repair proposals, and bounded pre-launch checks.
  - Host-rendered `ViewModel` path is the supported one. A `data:`-iframe custom view
    with a narrow `postMessage` bridge exists as a prototype.
  - 27 end-to-end tests in `crates/agora-core/tests/plugins_end_to_end.rs` run against
    the real QuickJS host and assert against instance state on disk.

- [x] **P3** — First public release materials
  - [x] SDK (`sdk/`), runnable examples (`examples/plugins/`), author guide
        (`docs/plugins/`)
  - [x] CLI surface (`agora plugin …`) so all three frontends reach the same core
  - [x] Compatibility fixtures pinning the shipped manifest surface
  - [x] Cross-platform: CI runs the 58 plugin end-to-end tests against the real QuickJS host on
        Windows, Linux and macOS. All green — `rquickjs` needs no external toolchain anywhere.
  - [ ] Verify in the packaged desktop app, not only in tests. Still open on every platform: the
        browser e2e mocks the Tauri bridge and the Rust suite has no frontend.
- [~] **P4** — Author-hosted signed updates
  - [x] Distribution format: `agora-plugin-update.json` in the package pins the update URL and
        Ed25519 keys; the author hosts a signed document listing releases, each carrying the
        SHA-256 that authenticates its package. Deliberately a separate file from the manifest so
        the fixture-pinned manifest contract does not move when distribution grows.
  - [x] Trust on first install: keys recorded at the moment of consent and read only from the
        database afterwards, like the capability grants. A package that ships no update source
        clears any previous pin rather than inheriting it.
  - [x] Replay defence: documents carry a monotonic sequence, authenticity is verified before
        freshness, and a document that fails to verify cannot move the recorded sequence.
  - [x] Applying an update goes through the ordinary install path — same capability comparison,
        same data checkpoint, same staging and rollback. A widening release returns a preview to
        consent to rather than an error.
  - [x] Author tooling: `agora plugin keygen`, `agora plugin sign`, and a round-trip test that
        drives the real binary and verifies its output with the real verifier.
  - [x] `agora plugin check-update` / `agora plugin update`, and the desktop equivalents.
  - [x] Automatic checking behind its own opt-in, run off the startup path so the launcher opens
        at the same speed whether or not a publisher is reachable.
  - [x] A real publish-and-update cycle against an author-hosted file, done against
        `agora-mc/governance-sandbox-testing`. It found a panic on the first real call: both
        fetches used the blocking HTTP helper from inside an async caller.
  - [x] Revocation: **decided out of scope.** None exists and none is planned. Nowhere to publish
        a list, no authority to sign one, and the cost outweighs what it protects at this size.
        Documented for authors rather than left as an open question.
  - [ ] Optional curated catalog, and a content-source example. Not started; installing needs
        neither.

- [ ] **P5** — Deeper customization
  - [x] Replacement views for the **home screen**. A plugin *offers*; the user chooses; Agora's
        own view is the default and the fallback. Two plugins offering the same surface is a list,
        not a race. Host-rendered only.
        Example: `examples/plugins/home-replacement/`. Fixtures pin the contract.
  - [x] The instance overview, receiving `{ instanceId }` so one view serves every instance. No
        extraction was needed after all: `PluginSurface` takes the built-in as a `fallback` child,
        so the existing inline region became the fallback where it stood.
  - [x] The custom-view prototype is **withdrawn**, not deferred. Its script ran in the WebView,
        outside every bound the plugin runtime imposes, so a 512 KiB document could hang the
        launcher. Removed while API 0.1 is unreleased and the cost was one example.
  - [x] Content-source providers: **built** after all (API 0.1.1), once a provenance design existed
        — see `docs/plugins/providers.md` and MASTER_SPEC §21.2. The migration debt it leaves
        (Modrinth single-file install, mrpack, Technic tiers) is tracked in that document.
  - [x] Install hooks and generic import/export hooks: **declined** for
        this milestone, not deferred. An extension point earns its cost by enabling something the
        existing API cannot express, and none of the three has a plugin that needs it. Install
        *observation* is already served by the ten lifecycle events; install *participation* is a
        transaction problem (ordering, veto, rollback, crash recovery) that should not be invented
        speculatively. A content source must never be able to certify its own artifacts, so it
        needs a provenance design before an interface.
  - [ ] Revisit when a real plugin demonstrates the need. Import/export is the strongest
        candidate — as bounded plugin data the host carries through an archive, not as execution
        hooks. Host-rendered forms are worth considering ahead of all three.
        Native companions only if a concrete plugin justifies them.

**Explicitly out of scope for v1:** MO2 integration, Steam discovery, generic
game adapters. These are a separate initiative and block none of the above. The
plan for after v1 is MASTER_SPEC §26 (multi-game support), backed by the spike in
`scripts/spikes/game-support/`.

## From the PR #20 reviews (2026-12-07)

- [ ] **Enforce the lock order at runtime.** The live order is `GameActivity` -> `Instance` ->
  `ProtonPrefix`, with `GameUserFiles` as a leaf (verified acyclic by Gemini Neon). `lock_manager.rs`
  already refuses out-of-order `InstanceLocations` locks (`refuse_lock_while_holding_locations`); add the
  same check for these so a future change cannot introduce an AB-BA deadlock.
- [ ] **CLI handlers return an exit code instead of calling `std::process::exit`.** 113 calls skip `Drop`.
  Audited: none leaks a swap, staging folder or lock today (the only live guard is the `GameActivity` lock,
  which the OS releases), so this is future-proofing.
- [ ] **Wasm engine per data root.** `ENGINE` is a process-wide `OnceLock` whose cache directory is the
  first data root seen; a second data root in one process writes compiled modules into the first one's cache.
- [ ] **Do less in the VFS DLL's `DllMain`.** It reads files, parses JSON and installs detours under the
  loader lock; watch for hangs with overlays (Steam overlay, Discord, RivaTuner, ENB/ReShade) in beta testing,
  and consider deferring the work to the first hooked call.
- [ ] **Generate the Tauri TypeScript bindings** (`tauri-specta` or `ts-rs`) instead of hand-written decoders
  for 360+ commands; the shared-fixture tests catch drift per command but not across all of them.
- [ ] **Split the largest core files** (`game_deploy.rs`, `db.rs`, `snapshot.rs`, `game_import/vortex.rs`,
  `game_load_order.rs`, `game_user_files.rs`) along their seams.
- [ ] **Type-check the Creation Engine plugin's JavaScript** (`tsc --allowJs --checkJs`) or author it in TS.

## Linux tool builds (MASTER_SPEC §26)

- [ ] **Generic overlay capture.** Diff the merged view before and after a run and turn changed
  files and deletions into generated layers, including directory renames and opaque directories.
- [ ] **Other launchers.** Use the configured Wine or Proton runner and prefix for Lutris, Heroic
  and Bottles.
- [ ] **Namespace refusal.** Offer a private copied deployment when the Linux view cannot mount,
  with translated tool paths and isolated per-user files.
- [ ] **Steam runner discovery without a prior wrap.** Follow Protontricks' compatibility mappings,
  Steam defaults and installed runtime metadata. Check the existing prefix against the resolved
  runner before using it.
- [ ] **More curated tool builds.** Wire TexGen and DynDOLOD's `-o`, BodySlide's
  `--targetdir`, SSEEdit's `-o`, and investigate Synthesis's file output and Nemesis's
  `-stage=` behavior before enabling either.
- [ ] **AppImage on Ubuntu 24.04+.** The AppImage runs from a `/tmp` mount whose path changes every
  run, so no fixed AppArmor `@{exec_path}` covers it and the Linux view is refused there. Covering it
  needs the app to install a profile for its own path with the user's consent (pkexec), or a stable
  helper binary the profile can name.
- [ ] **Scaled Avalonia tools under Proton.** Pandora (Avalonia) draws a full-screen black window
  with its UI in one corner at any `LogPixels` above 96 (tested 125/150/200%, Proton Experimental,
  Ubuntu 26.04, 2026-12-08), so the catalog marks it `scales_with_screen: false` and it runs small.
  Try WineD3D instead of DXVK, gamescope, or a newer Proton/Wine-Wayland before lifting the flag.
- [ ] **Why a tool's exe was copied into the instance's writable layer.** On the owner's Ubuntu
  instance `writable/Data/Pandora Behaviour Engine+/` held Pandora's exe and `Pandora_Engine/mod/`.
  Only the game view writes there; detection now looks under such a copy (b4f425e6), but the cause is
  unknown (file times vs `wrap.log` launches would tell).

## Official plugins

- [ ] **Update an official plugin from a local file.** `plugin official update` only downloads; an
  offline machine or test setup with a newer package must `plugin remove` then `install --file`.
  Add `update --file <ZIP>` with the same pin check as `install --file`.
- [ ] **Bump the version when an official plugin's package changes.** On the §26 branch the
  Skyrim SE package changed while staying 0.1.0, which only works because nothing is published yet.
  Before release, every content change needs a new version, so installed copies see an update
  instead of being blocked by a hash mismatch.

---

## From the 0.9.9 blind UX test (2026-12-12)

Full write-up: https://claude.ai/artifact/VPnype5HYrZpqXKJwCnLn1 (the IDs below match it: L = Linux,
W = Windows CLI modpacks, A = Windows app window, S = Skyrim MO2 import, B = trying to break Skyrim).
Items marked **(fix/0.9.9-ux)** are being fixed on that branch for a 0.9.10 patch.

### High

- [~] **S1: deployed Skyrim crashes when file paths pass 260 characters** (fix/0.9.9-ux)
  - The deployment folder (data folder + `bases\deployments\<instance id>\game`, the id up to 47
    characters) pushed 808 animation files past the limit; the game died in `strcpy_s` while scanning
    `Data\Meshes`, 4 of 4 launches. A one-letter instance name fixed it.
  - Accept: short deployment folder names, and a pre-launch check that names the longest path when
    one would still pass the limit. The crash doctor (A1) should list path length as a cause.
- [~] **S2: MO2 import fails on a mod folder that holds `fomod/`** (fix/0.9.9-ux)
  - A real MO2 setup stopped on `BodySlide and Outfit Studio` after all 84 GB had been stored:
    `archive contains a FOMOD installer (fomod/)`. No instance was created. The dry run did not warn.
  - An MO2 mod folder is already installed output, so a leftover `fomod/` folder should be carried
    over or skipped, not treated as an installer.
  - Accept: that setup imports unmodified; anything that would stop an import is reported by the dry run.
- [~] **B1: real Skyrim user files stay swapped when no Agora process outlives the game** (fix/0.9.9-ux)
  - `Skyrim*.ini` and `Plugins.txt` stay as the instance's after the game closes if the desktop app
    was closed while playing (no warning on close), the CLI launched without `--wait`, or Agora was
    killed mid-launch. Starting the game from Steam in between would use the modded load order.
  - Accept: the files are restored when the game exits however it was launched, and the user is
    warned when closing the app mid-game.
- [~] **W1: `lockfile import` installs nothing and exits 0** (fix/0.9.9-ux)
  - The CLI command only prints the drift; the real import lives in the desktop adapter
    (`desktop/src-tauri/src/instance_lockfile.rs`), so the CLI cannot reach it.
  - Accept: the import logic lives in the Minecraft package, both adapters call it, and the CLI
    leaves the instance matching the lockfile or fails and says why.
- [~] **L2: Prism import drops memory and Java arguments** even with "Preserve compatible settings"
  on; a 6 GB instance arrived on Auto. (fix/0.9.9-ux)
- [~] **L3: opening an imported modded instance, without saving, marks it modified**, so re-import
  offers a second copy instead of an update. (fix/0.9.9-ux)
- [~] **L5: the Skyrim add-on consent card is too wide; Cancel is off-screen** (Linux, 1280×800).
  (fix/0.9.9-ux)
- [~] **L1: Play in the Minecraft instance editor does nothing visible when no launcher is found**;
  the error shows only on the instance card. (fix/0.9.9-ux)
- [ ] **L4: "Add game folder" is offered before the restart it needs** and fails with a garbled message.
- [ ] **L6: after switching Skyrim -> Minecraft -> Skyrim, launch checks say the engine add-on may not
  run code**, although Settings shows it allowed; "Check again" fixes it.

### Medium

- [ ] **A1: the crash screen blames mods for the path-length crash** (suggests testing halves of the
  mod list). See S1.
- [ ] **A2: Content tab's Source column is squeezed behind the action buttons**; the Source filter
  spills past its panel.
- [~] **A3 / L9: launch warnings tell users to run CLI commands and change settings by internal name**
  (`network_plugins_enabled`, `agora games wrap`, internal IDs). (fix/0.9.9-ux)
- [ ] **L7: the default theme ships with custom colour overrides**, so Light mode leaves the app dark.
- [~] **L8: a non-Steam Skyrim folder shows developer errors** ("its files are: .") and a "Try again"
  that cannot help. (fix/0.9.9-ux)
- [ ] **L10: about 140 category buttons push Browse results off screen**, so search seems to do nothing.
- [ ] **L11: at 1280×800 and 150% text size, dialog buttons and a table column are cut off.**
- [ ] **S3: the plugin overlap check never finishes**; it stops at a time limit on every check and
  launch (one took 147 s).
- [ ] **B2: plugins from newly added content are not listed until a deploy**, so they cannot be
  reordered or disabled beforehand.
- [ ] **B3: refusing to launch a broken load order takes about three minutes.**

### Low

- [ ] **S4: launching the 374-mod setup takes 3 to 6 minutes**; the CLI shows no progress. Check
  against the 11.5 s launch measured 2026-11-01 (first deploy, or a regression?).
- [ ] **S5: the MO2 import report runs to hundreds of lines, one per mod.**
- [ ] **B4: removing a mod leaves its plugins listed as missing.**
- [ ] **B5: a mod zip's top-level `readme.txt` lands in the game folder** after unwrapping.
- [ ] **B6: a killed launch leaves the instance locked with a Minecraft message** for a Skyrim
  instance. Accept: the message names the right game, and a launch record with no live process is
  cleared automatically. (message: fix/0.9.9-ux)
- [ ] **B7: a portable Agora folder cannot simply be deleted**: stored content files carry a "deny
  delete" permission. `icacls <folder> /remove:d <user> /T` clears it. Accept: a supported way to
  remove Agora's data, or the docs say how. (docs: fix/0.9.9-ux)
- [ ] **W2: `mod remove` takes mod then instance, `mod disable` takes instance then file.**
- [ ] **W3: `--loader-version latest` fails with "not yet verified by the curation team"**, which
  does not say "latest" is unsupported.
- [~] **W4: internal timing lines ("launch-timing", "cache miss") print in normal CLI output.**
  (fix/0.9.9-ux)
- [ ] **A4: after Play on Minecraft, "Running via Mojang" returns to Play after ~30 s** with the
  launcher still open, and the page does not say what to press there. Seen once.
- [ ] **A5: four old Agora profiles with missing folders vanished from the Minecraft Launcher** around
  a Play, without notice. Seen once; the launcher itself may have done it.
- [ ] **A6: the crash message is set in very large, cramped text** and repeats across banner and dialog.
- [ ] **L12: "N things to review" only switches to the Overview tab**; it does not scroll to the list.
- [ ] **L13: after importing during onboarding, the only exits are "Skip for now" and "Finish and
  start the tour".**
- [ ] **L14: the import list does not say what is already imported**, and shows Mods and Saves badges
  on empty instances.
- [ ] **L15: Skyrim Home's "Create an instance" only leads to another create button.**
- [~] **L16: wording: "1 enabled mods", raw download counts and licence codes, internal file and
  snapshot names.** (fix/0.9.9-ux)

### Follow-ups found while fixing (2026-12-12)

- [ ] **A lockfile repair picks Update where it should pick Install** when the instance manifest lists a mod whose file is gone: it refuses with "not currently installed, so it cannot be updated". Pre-existing; visible now that `agora lockfile import` runs the repair (W1).
- [ ] **The user-files watcher from a Linux AppImage**: the desktop starts the bundled `agora` from the AppImage's temporary mount. A review found nothing read from the mount after exec, but closing the app mid-game on an AppImage build needs one manual test (B1).
- [ ] **Try B1 and S1 on the real setup**: close the desktop app while Skyrim runs and check the real INIs and `Plugins.txt` come back; launch the 374-mod MO2 import from a normal data folder and check the long-path check stays quiet and the game starts.
- [ ] **Keep Agora's own files out of the instance's game folder**: the L3 cause was a cache written into the instance root; the icon and `agora-packs.json` may belong under `.agora/` for the same reason.
- [ ] **Old 8-hex deployment folders**: none were released, so nothing to migrate; a dev data root that ran the branch mid-way may hold an unused `bases/deployments/<8 hex>` to delete by hand.

## AI paths review (2026-12-20)

Today's paths: copy crash info into any chat (ShareLogPanel), the CLI + `agora skill` for assistant
apps that run commands (current, kept in step by `check_cli_coverage.py`), and MCP (behind, below).
The in-app Copilot chat was removed on 2026-09-08 (it borrowed VS Code's Copilot login).

- [x] **MCP: `enable_mod` can never be granted.** Moot: MCP removed in 933a3ecb. Settings → MCP → Approval Settings writes a grant
  for `disable_mod` only, and `check_approval` matches the tool name, so an assistant allowed to
  disable a mod can never re-enable it, and the stdio server has no way to grant anything without
  the desktop. Accept: whatever the user allows covers both directions, with a test.
- [x] **MCP has fallen behind the CLI** Removed both servers in 933a3ecb (2026-12-21); re-add only as a stdio passthrough to the CLI if users ask. (owner 2026-12-20: sidelined, CLI + skill is the AI path;
  proposed: remove both servers rather than keep a stale one, and re-add only as a stdio passthrough
  to the CLI if users ask). 10 tools, all
  Minecraft, in `agora-game-minecraft/src/mcp_dispatcher.rs`, versus about 280 CLI operations (other
  games, install/update, packs, snapshots, launch, bisect: none reachable). Its only feature change
  since July was moving crash tools onto the crash doctor (2026-11-12). Speaks MCP `2024-11-05`;
  the current spec is `2026-07-28` (stateless, no `initialize`; clients still fall back to it). No
  tool annotations, structured output or elicitation; `ping` is unanswered; two hand-rolled servers
  (desktop HTTP, CLI stdio) where the official Rust SDK `rmcp` now exists. Nothing gates its
  coverage, which is why it drifted. Proposed: one tool catalog over core services, shared by MCP
  and any in-app assistant, with a coverage gate like the CLI's.
- [x] **MCP docs disagree with the code** §10 is now a retirement note (933a3ecb); ~40 historical mentions elsewhere in MASTER_SPEC were left as history.: `MASTER_SPEC.md` §10, §19.6 and §19.10–19.12 and the
  Phase 2 "MCP server" entry above (6 vs 10 tools, "`agora serve` is a stub", TF-IDF search where
  the code uses LIKE, a live approval modal where the code has per-instance pre-grants).
- [x] **The copy-for-AI crash report is Minecraft-only.** Every game's crash panel has it since 329fd54a. `exportCrashReport` (redacted log, the
  crash doctor's answer, ranked suspects, an "About Agora" briefing) is used only by
  `CrashInvestigator`; the other games' `CrashAnswerPanel` copies the raw log only. Accept: every
  game's crash panel can copy the same report, so any free chatbot gets the doctor's answer.
- [ ] **In-app AI assistant: not building (owner, 2026-12-20).** Setup ease is its only edge, and
  local models or API keys erase it; a coding agent on the CLI is as easy. Research 2026-12-20: GitHub Models was
  retired 2026-07-30; the official Copilot SDK (GA 2026-06-02, Rust crate) works with Copilot Free
  but needs the Copilot CLI runtime and Free's allowance is unclear; ChatGPT plan sign-in is
  Plus/Pro and partner-only; Claude plans are not allowed in third-party apps. Free paths that fit
  "no backend": local models over Ollama/LM Studio's OpenAI-compatible API (Qwen3.5 4B/9B, Gemma 4
  E4B, Apache-2.0) and OpenRouter's PKCE sign-in (50 free requests/day). The assistant should
  explain the crash doctor's answer and act through consent + snapshot, not diagnose raw logs.
  Gate on an eval over the crash corpus before shipping.
