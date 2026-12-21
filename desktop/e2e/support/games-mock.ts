import type { Page } from '@playwright/test';
import { expect } from '@playwright/test';

/**
 * A mock of Tauri's `__TAURI_INTERNALS__` for specs that exercise the multi-game shell.
 *
 * Unlike the older specs, which answer any unknown command with `null`, this one answers from a
 * per-test table and treats every other command as a bug in the test: it records the name and
 * rejects the call, and `expectNoUnmockedCommands` fails the test when anything was recorded.
 * A `null` reply therefore means "the command answered with nothing", never "I forgot it".
 *
 * Settings are the one stateful part. `get_setting` and `set_setting` read and write
 * `localStorage`, so a value written before a reload is still there after it, the way the real
 * settings store behaves across restarts.
 *
 * Tauri's own `plugin:*` protocol calls (event listeners and the like) are not application
 * commands and are answered without being recorded.
 */

/** Replies by command name. Values are plain data: they cross into the page as JSON. */
export interface GamesMockTable {
  replies: Record<string, unknown>;
  /**
   * Replies handed out in order for one command, then `replies` takes over.
   * Used where the real command answers differently per call, such as an
   * install that first asks for consent and then installs.
   */
  sequences?: Record<string, unknown[]>;
  /** Settings the app starts with. Values written later by `set_setting` take precedence. */
  settings?: Record<string, unknown>;
}

const SETTINGS_STORE_KEY = '__agora_games_mock_settings';
const UNMOCKED_LOG_KEY = '__agora_games_mock_unmocked';

/** Installs the mock before any page script runs. Call it before `page.goto`. */
export async function installGamesMock(page: Page, table: GamesMockTable): Promise<void> {
  await page.addInitScript(
    ({ table, settingsKey, unmockedKey }) => {
      // An instance's merged packs (MASTER_SPEC 34.7): one base member and one merged kit, with
      // only the fields the Packs section reads spelled out honestly.
      const packMembers = {
        instance: 'test-instance',
        legacy: false,
        members: [
          {
            member_id: 'base',
            role: 'base',
            kit: false,
            source: { provider: 'modrinth', project: null, display_name: 'Community Survival' },
            revision: {
              version_id: 'version-1',
              version_number: '1.2.0',
              archive_sha256: 'c'.repeat(64),
            },
            pins: { minecraft: '1.21', loader: 'fabric', loader_version: '0.19.5' },
            adapted_to: null,
            installed_at: '2026-10-01T10:00:00Z',
            baseline: [
              {
                path: 'mods/sodium.jar',
                sha256: 'a'.repeat(64),
                size: 1024,
                project: 'sodium',
                provider: 'modrinth',
                version_id: 'sodium-1',
              },
            ],
          },
          {
            member_id: 'member-2',
            role: 'merged',
            kit: true,
            source: { provider: 'modrinth', project: 'optimization-kit', display_name: 'Optimization Kit' },
            revision: {
              version_id: 'version-2',
              version_number: '2.0.0',
              archive_sha256: 'd'.repeat(64),
            },
            pins: { minecraft: '1.21', loader: 'fabric', loader_version: '0.19.5' },
            adapted_to: null,
            installed_at: '2026-10-02T10:00:00Z',
            baseline: [
              {
                path: 'config/sodium-options.json',
                sha256: 'e'.repeat(64),
                size: 512,
              },
            ],
          },
        ],
      };
      // The smallest review that asks every kind of question: one version decision, one file
      // decision, and one unanswered look-alike — which is what keeps `applicable` false.
      const packReview = {
        reviewId: 'review-1',
        revision: 0,
        plan: {
          applicable: false,
          broken: false,
          alreadyInstalled: false,
          changes: [{ path: 'mods/sodium.jar', change: 'updated' }],
          decisions: [
            {
              kind: 'version',
              identity: { project: 'sodium' },
              reason: 'different_versions',
              installed: 'a'.repeat(64),
              incoming: 'b'.repeat(64),
              incomingAvailable: true,
              options: ['a'.repeat(64), 'b'.repeat(64)],
              default: 'a'.repeat(64),
              selected: 'a'.repeat(64),
            },
            {
              kind: 'file',
              path: 'config/sodium-options.json',
              reason: 'both_modified',
              installed: 'e'.repeat(64),
              incoming: 'f'.repeat(64),
              incomingAvailable: true,
              options: ['e'.repeat(64), 'f'.repeat(64)],
              default: 'e'.repeat(64),
              selected: 'e'.repeat(64),
            },
            {
              kind: 'sameMod',
              primaryId: 'iris',
              first: { project: 'iris' },
              second: { provider_project: { provider: 'modrinth', project: 'iris-shaders' } },
            },
            // The pack is pinned to another loader family, so migrating is not offered: the
            // one answer left is adapting it to the instance's pins (MASTER_SPEC §34.6).
            {
              kind: 'packPinMismatch',
              members: [
                {
                  memberId: 'member-2',
                  name: 'Optimization Kit',
                  pins: { minecraft: '1.20.1', loader: 'forge', loader_version: null },
                },
              ],
              instance: { minecraft: '1.21', loader: 'fabric', loader_version: '0.19.5' },
              options: ['adapt'],
              migrateUnavailable: 'The pack is a forge pack, so the instance cannot migrate to it.',
              selected: null,
            },
            // A catalog pack's optional mod (`default: false` means optional, not recommended).
            // It has a default, so it does not block the change on its own.
            {
              kind: 'packMod',
              key: 'sodium-extra',
              modId: 'sodium-extra',
              default: false,
              selected: false,
            },
          ],
          issues: [],
        },
        warnings: [],
      };
      let nextReviewId = 1;
      const openPackReviews = new Map<string, { instanceId: string; revision: number }>();
      const packNotReviewed = {
        code: 'ERR_PACK_NOT_REVIEWED',
        message: 'This pack review is unavailable or does not match the displayed instance and revision.',
      };
      // The shell asks which games are turned off on every start. A null answer is a failed list,
      // which hides nothing (specs that need rows pass their own). The game switcher asks for each
      // game's exe icon; null means "this game has none".
      const replies: Record<string, unknown> = {
        cancel_operation: true,
        games_support_list: null,
        games_steam_status: [],
        games_icon: null,
        // A game instance's own image; null means it has none and shows its generated tile.
        games_instance_icon: null,
        // A game's Home (where a game opens) shows a strip of its catalog. Empty unless a spec
        // passes entries.
        games_catalog_list: { entries: [], instances: [] },
        // A verified registry that lists no official plugins. Specs that need a
        // card pass their own entry; an unanswered command would fail the test.
        list_official_plugins: { plugins: [], unavailableReason: null },
        // An instance's crash answers: none unless a spec passes one. The overview card stays
        // hidden for an empty list, so every other instance-page spec sees the page it did before.
        list_crash_answers: { answers: [], latestVerdict: null, retainedCrashes: 40 },
        // The crash answer dialog's copy buttons read these only when clicked; a spec that
        // clicks them passes its own reply. Defaults keep an unmocked call from failing a test.
        read_crash_artifact: 'a crash log',
        export_crash_report: '# crash report',
        // The Steam/Proton panel is a Linux-only addition. The mock is not Linux, so the page
        // draws nothing unless a spec says otherwise.
        games_instance_steam_status: {
          supported: false,
          appId: null,
          expected: '',
          configured: null,
          wrapperPresent: false,
          files: [],
          problems: [],
          note: '',
        },
        // The last wrapper launch is Linux-only too: off Linux the reply says so and the page
        // draws nothing.
        games_instance_last_wrap: {
          supported: false,
          at: null,
          startedOnly: false,
          modsApplied: true,
          mechanism: '',
          note: null,
          entry: null,
        },
        // A game with no load order lists keeps the single-list wording, and a game page's
        // content tab asks for the tools that run on one item. Specs that need rows pass their own.
        games_plugins_lists: { lists: [] },
        // The Plugins tab reads the user's load order rules for the section under the table. A
        // list with no overlaps reader asks for no conflicts, and a spec that drives the two
        // actions answers those itself.
        games_plugins_rules: { rules: [] },
        games_plugins_conflicts: { pairs: [], patched: 0, decided: 0, implicitPairs: 0, notes: [] },
        games_plugins_rule_add: { changed: true, rules: [], overlaps: null, overlapsError: null },
        games_plugins_rule_remove: { changed: true, rules: [], overlaps: null, overlapsError: null },
        games_tools_list: { instanceId: '', tools: [], known: [] },
        // The Import dialog opens on Mod Organizer 2, so a Vortex scan is asked for only when the
        // user picks Vortex. An empty store is the honest default; a spec that imports passes its
        // own games.
        games_import_vortex_scan: { store: '', games: [], warnings: [] },
        // The sharing setting lives on the Minecraft Settings page; a game-page
        // spec never changes it, but answering it keeps an errant visit honest.
        get_content_sharing: 'link',
        preview_content_sharing_conversion: {
          instances: 0,
          summary: { filesConverted: 0, filesAlready: 0, bytes: 0, skipped: [] },
          warnings: [],
        },
        set_content_sharing: null,
        // The Settings page's Accounts section asks whether the saved account list needs
        // repair. A healthy store is the default; a spec that needs the notice passes one.
        msa_account_store_status: {
          needs_repair: false,
          corrupt_file: null,
          detected_at: null,
          message: null,
        },
        // The shell asks for recognised downloads on every page for the Library badge. A null
        // list is a failed read; an empty one is "nothing new", which is what these specs mean.
        downloads_list: [],
        downloads_scan: 0,
        downloads_default_folder: null,
        downloads_ignore: null,
        // The instance page's Packs section reads an instance's merged members (MASTER_SPEC 34.7).
        pack_list: packMembers,
        ...table.replies,
      };
      const sequences: Record<string, unknown[]> = {};
      // An exhausted sequence keeps answering its last reply. A page may ask again for the same
      // command (React StrictMode runs effects twice in the dev config), and the scripted answer
      // that was true for the second call stays the true one until the test changes it.
      const sequenceLast: Record<string, unknown> = {};
      // A command may be asked twice in the same task (React StrictMode runs an effect twice in
      // the dev config). Both calls must see the same scripted answer, or the second step of a
      // sequence would be used before the thing it answers for has happened. Calls in later tasks
      // advance the sequence.
      const turnReplies: Record<string, unknown> = {};
      const turnPending: Record<string, boolean> = {};
      for (const [command, queue] of Object.entries(table.sequences ?? {})) {
        sequences[command] = [...queue];
      }
      const seeded: Record<string, unknown> = { onboarding_complete: true, ...table.settings };
      const stored = JSON.parse(localStorage.getItem(settingsKey) ?? '{}') as Record<string, unknown>;
      const settings: Record<string, unknown> = { ...seeded, ...stored };
      const persistSettings = () => localStorage.setItem(settingsKey, JSON.stringify(settings));
      persistSettings();

      const callbacks = new Map<number, (payload: unknown) => void>();
      let nextCallback = 1;
      const recordUnmocked = (command: string) => {
        const list = JSON.parse(sessionStorage.getItem(unmockedKey) ?? '[]') as string[];
        list.push(command);
        sessionStorage.setItem(unmockedKey, JSON.stringify(list));
      };

      Object.assign(window as unknown as Record<string, unknown>, {
        __TAURI_INTERNALS__: {
          transformCallback(callback: (payload: unknown) => void) {
            const id = nextCallback++;
            callbacks.set(id, callback);
            return id;
          },
          unregisterCallback(id: number) { callbacks.delete(id); },
          invoke(command: string, args: Record<string, unknown> = {}) {
            if (command.startsWith('plugin:')) return Promise.resolve(1);
            if (command === 'games_tools_run' || command === 'games_user_tools_run') {
              const id = (args.onStarted as { id?: number } | undefined)?.id;
              const callback = id === undefined ? undefined : callbacks.get(id);
              callback?.({ index: 0, message: `tool-op-${id}` });
              callback?.({ index: 1, end: true });
            }
            if (command === 'get_setting') {
              const key = String(args.key);
              return Promise.resolve(Object.prototype.hasOwnProperty.call(settings, key) ? settings[key] : null);
            }
            if (command === 'set_setting') {
              settings[String(args.key)] = args.value;
              persistSettings();
              return Promise.resolve(null);
            }
            if (command === 'downloads_add' || command === 'downloads_ignore') {
              // Adding or ignoring a recognised download takes it out of the Library list, as the
              // real store does. A spec may still answer the command itself through `replies`.
              const list = replies.downloads_list;
              if (Array.isArray(list)) {
                const index = list.findIndex(
                  (row) =>
                    row !== null
                    && typeof row === 'object'
                    && (row as { sha256?: unknown }).sha256 === args.sha256,
                );
                if (index >= 0) list.splice(index, 1);
              }
              if (Object.prototype.hasOwnProperty.call(replies, command)) {
                return Promise.resolve(replies[command]);
              }
              return Promise.resolve(
                command === 'downloads_add'
                  ? { status: 'added', itemId: 'f'.repeat(64) }
                  : null,
              );
            }
            // Instance actions answer from their arguments, so a spec that renames, clones,
            // stops or restores sees the data it asked for instead of a fixed sample. A spec that
            // scripts one of them (a refusal, a list with entries) answers it itself.
            const scriptedHere = Object.prototype.hasOwnProperty.call(replies, command)
              || Object.prototype.hasOwnProperty.call(sequences, command);
            if (!scriptedHere && command === 'pack_plan') {
              const reviewId = `review-${nextReviewId++}`;
              const revision = packReview.revision;
              openPackReviews.set(reviewId, { instanceId: String(args.instanceId), revision });
              return Promise.resolve({ ...packReview, reviewId, revision });
            }
            if (!scriptedHere && (command === 'pack_replan' || command === 'pack_apply' || command === 'pack_discard')) {
              const reviewId = String(args.reviewId);
              const review = openPackReviews.get(reviewId);
              if (!review) return Promise.reject(packNotReviewed);
              if (command === 'pack_replan') {
                review.revision += 1;
                return Promise.resolve({ ...packReview, reviewId, revision: review.revision });
              }
              if (command === 'pack_discard') {
                openPackReviews.delete(reviewId);
                return Promise.resolve(null);
              }
              if (args.instanceId !== review.instanceId || args.revision !== review.revision) {
                return Promise.reject(packNotReviewed);
              }
              openPackReviews.delete(reviewId);
              return Promise.resolve({ snapshotId: 'snapshot-1', keptAside: [], cleanupPending: false });
            }
            if (!scriptedHere && command === 'games_instance_rename') {
              return Promise.resolve({ instanceId: args.instanceId, name: args.name });
            }
            if (!scriptedHere && command === 'games_instance_clone') {
              return Promise.resolve({ instanceId: `${String(args.instanceId)}-copy`, name: args.name });
            }
            if (!scriptedHere && command === 'games_instance_stop') {
              return Promise.resolve({ instanceId: args.instanceId, processesEnded: 1, playTimeMs: 0 });
            }
            if (!scriptedHere && command === 'games_instance_deleted_list') {
              return Promise.resolve({ entries: [], retentionDays: 30 });
            }
            if (!scriptedHere && command === 'games_instance_restore_deleted') {
              return Promise.resolve({
                instanceId: 'restored-1',
                originalInstanceId: 'grounded-1',
                renamed: Boolean(args.name),
              });
            }
            if (!scriptedHere && command === 'games_instance_purge_deleted') {
              return Promise.resolve({ purged: 0, failed: 0, kept: 0 });
            }
            if (command === 'games_support_set_enabled') {
              // The list a Settings toggle changes is the same one later reads get.
              const rows = replies.games_support_list;
              if (Array.isArray(rows)) {
                for (const row of rows) {
                  if (row && typeof row === 'object' && (row as { gameId?: unknown }).gameId === args.gameId) {
                    (row as { enabled?: unknown }).enabled = args.enabled;
                  }
                }
              }
              return Promise.resolve(null);
            }
            const queued = sequences[command];
            const scripted =
              Array.isArray(queued) || Object.prototype.hasOwnProperty.call(sequenceLast, command);
            if (scripted) {
              if (turnPending[command]) {
                const held = turnReplies[command];
                return Promise.resolve(Array.isArray(held) ? structuredClone(held) : held);
              }
              let next: unknown;
              if (Array.isArray(queued) && queued.length > 0) {
                next = queued.shift();
                sequenceLast[command] = next;
              } else {
                next = sequenceLast[command];
              }
              turnReplies[command] = next;
              turnPending[command] = true;
              setTimeout(() => {
                delete turnPending[command];
                delete turnReplies[command];
              }, 0);
              return Promise.resolve(Array.isArray(next) ? structuredClone(next) : next);
            }
            if (Object.prototype.hasOwnProperty.call(replies, command)) {
              const reply = replies[command];
              // A list is copied on the way out: a page that asks again after a toggle must see a
              // new value, not the same array object it already holds.
              return Promise.resolve(Array.isArray(reply) ? structuredClone(reply) : reply);
            }
            recordUnmocked(command);
            return Promise.reject(new Error(`Unmocked Tauri command in a games test: ${command}`));
          },
        },
        __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
      });
    },
    { table, settingsKey: SETTINGS_STORE_KEY, unmockedKey: UNMOCKED_LOG_KEY },
  );
}

/** Commands that were called without a table entry. Survives reloads within the test. */
export async function unmockedCommands(page: Page): Promise<string[]> {
  return page.evaluate((key) => JSON.parse(sessionStorage.getItem(key) ?? '[]') as string[], UNMOCKED_LOG_KEY);
}

/** The stored value of a setting, as the app last wrote it (or the table's seed if it never did). */
export async function storedSetting(page: Page, key: string): Promise<unknown> {
  return page.evaluate(
    ({ storeKey, key }) => (JSON.parse(localStorage.getItem(storeKey) ?? '{}') as Record<string, unknown>)[key] ?? null,
    { storeKey: SETTINGS_STORE_KEY, key },
  );
}

/** Fails the test if the app called a command the table does not answer. */
export async function expectNoUnmockedCommands(page: Page): Promise<void> {
  expect(await unmockedCommands(page), 'commands the games table does not answer').toEqual([]);
}

/**
 * Replies for the sections other slices mount on the same game page, empty. The Setup tab shows
 * installs, bases, game folders and recovery together, the Library shows the store and the
 * catalog, and the Instances tab lists instances: a spec about one of them still renders the
 * others, and an unanswered command fails the test. Put this first in a spec's boot replies so
 * the spec's own entries override it.
 */
/**
 * What the header of a game instance page reads on every one of its pages: the instance and its
 * launch checks. Specs for the other pages spread this in so the header has an answer.
 */
export function instanceHeaderReplies(instanceId: string): Record<string, unknown> {
  return {
    games_instance_get: {
      instanceId,
      gameId: 'skyrim-se',
      gameName: 'Skyrim Special Edition',
      name: 'Test instance',
      pinned: true,
      store: 'steam',
      version: '1.6.1170',
      build: null,
      baseId: 'skyrim-se_steam_1.6.1170',
      installId: null,
      unpinnedReason: null,
      deployment: null,
      saves: 'shared',
      createdAt: '2026-10-01 10:00:00',
      lastLaunchedAt: null,
      lastPlayedAt: null,
      playTimeMs: 0,
      running: false,
      capabilities: {
        launch: true,
        stop: true,
        rename: true,
        clone: true,
        trash: true,
        openFolder: true,
        playTime: true,
      },
    },
    games_instance_check: { instanceId, checked: true, status: 'ok', findings: [], passed: [] },
  };
}

export const OTHER_SLICES_REPLIES: Record<string, unknown> = {
  games_instance_list: { instances: [] },
  games_discover: { folders: [], warnings: [] },
  games_user_files_status: { sessions: [] },
  games_base_list: { bases: [], damaged: [] },
  games_content_list: { items: [], damaged: [] },
  games_catalog_list: { entries: [], instances: [] },
  games_library_list: { items: [], damaged: [], warnings: [] },
  games_library_fill_details: { considered: 0, updated: 0, skipped: [], warnings: [] },
  games_library_unused: { items: [], totalSize: 0, warnings: [] },
  games_library_instances: { instances: [], warnings: [] },
  games_library_icon: null,
  games_library_cache_icon: { saved: false, matched: 0, iconDataUrl: null },
  downloads_list: [],
  downloads_scan: 0,
  downloads_default_folder: null,
};

/**
 * What the Settings page reads when it opens, for tests that reach a game's own Settings pages
 * (Installs, Bases, Recovery). Signed out, keyring storage unknown, not portable.
 */
export const SETTINGS_PAGE_REPLIES: Record<string, unknown> = {
  is_portable_mode: false,
  msa_get_status: null,
  msa_list_accounts: [],
  credential_storage_status: null,
  get_auth_status: false,
};
