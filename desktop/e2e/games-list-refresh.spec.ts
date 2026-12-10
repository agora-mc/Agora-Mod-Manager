import { test, expect, type Page } from '@playwright/test';
import { expectNoUnmockedCommands, installGamesMock, OTHER_SLICES_REPLIES, SETTINGS_PAGE_REPLIES } from './support/games-mock';

/**
 * The game switcher has to follow the games on this machine, not the games there were at launch.
 *
 * A player who connects a game's files — adds the folder it is in, or finds it after a scan — used
 * to see the new game only after restarting Agora, because the shell read the list of games with
 * identified installs once and never again. The same held for a folder being removed.
 *
 * The list is now reread when the list can have changed, announced on the window the way a game
 * being turned on or off already was (`agora-game-support-changed`).
 */

const BOOT_REPLIES = {
  ...OTHER_SLICES_REPLIES,
  ...SETTINGS_PAGE_REPLIES,
  get_windows_accent_color: null,
  get_registry_status: { has_cached_db: false, checked: true, message: 'Missing' },
  check_registry_update: { has_cached_db: false, checked: true, message: 'Missing' },
  list_instances: [],
  list_snapshots: [],
  for_you_items: [],
  query_launch_state: [],
  check_all_instance_health: [],
  take_pending_cli_launch: null,
  get_governance_config: null,
  plugins_emergency_stop: true,
  list_plugins: [],
  list_plugin_contributions: [],
  get_connectivity_status: { state: 'unknown', last_outcome_at: null },
  list_recent_play: [],
  games_support_list: [
    { gameId: 'minecraft', name: 'Minecraft: Java Edition', source: { kind: 'builtIn' }, enabled: true, canDisable: false },
    { gameId: 'skyrim-se', name: 'Skyrim Special Edition', source: { kind: 'plugin', pluginId: 'agora.skyrim' }, enabled: true, canDisable: true },
  ],
};

const SKYRIM_PATH = 'D:/Games/Skyrim Special Edition';

const skyrimInstall = {
  installId: 'direct-d-games-skyrim-special-edition',
  store: 'direct',
  name: 'Skyrim Special Edition',
  location: SKYRIM_PATH,
  storeVersion: null,
  storeBuild: null,
  addOnCount: 0,
  installBytes: null,
  runtime: {
    status: 'identified',
    runtime: { game: 'skyrim-se', store: 'direct', version: '1.6.1170', build: null },
    source: 'executable',
  },
};

const skyrim = { gameId: 'skyrim-se', name: 'Skyrim Special Edition', installs: [skyrimInstall] };

/**
 * The discovery commands from a small stateful script: no game is found until a folder is added,
 * and none is found again once that folder is removed. Everything else is the table's answer.
 */
async function driveFolders(page: Page) {
  await page.addInitScript((config) => {
    const tauri = (window as unknown as { __TAURI_INTERNALS__: { invoke: (c: string, a?: Record<string, unknown>) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const original = tauri.invoke;
    let folders: { path: string; present: boolean }[] = [];
    tauri.invoke = (command: string, args: Record<string, unknown> = {}) => {
      switch (command) {
        case 'pick_directory':
          return Promise.resolve(config.path);
        case 'games_list':
          return Promise.resolve({ games: folders.length > 0 ? [config.game] : [] });
        case 'games_discover':
          return Promise.resolve({ folders, warnings: [] });
        case 'games_add_folder':
          folders = [{ path: config.path, present: true }];
          return Promise.resolve({ path: config.path, gameId: 'skyrim-se', gameName: 'Skyrim Special Edition' });
        case 'games_remove_folder':
          folders = [];
          return Promise.resolve(args.path);
        default:
          return original(command, args);
      }
    };
  }, { path: SKYRIM_PATH, game: skyrim });
}

test.afterEach(async ({ page }) => {
  await expectNoUnmockedCommands(page);
});

test('a game folder added in Settings puts the game in the switcher without a restart', async ({ page }) => {
  await installGamesMock(page, { replies: BOOT_REPLIES, settings: { active_game: 'minecraft' } });
  await driveFolders(page);
  await page.goto('/');

  // Nothing but Minecraft on this machine: no switcher to offer.
  await expect(page.getByTestId('game-switcher')).toHaveCount(0);

  await page.getByRole('navigation', { name: 'Main navigation' }).getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tablist', { name: / pages$/ }).getByRole('tab', { name: 'Game support' }).click();
  await page.getByRole('button', { name: 'Add game folder for Skyrim Special Edition' }).click();
  await expect(page.getByRole('status').filter({ hasText: `Added ${SKYRIM_PATH} as Skyrim Special Edition.` })).toBeVisible();

  // The shell follows the same add: Skyrim is offered, with no reload in between.
  const switcher = page.getByTestId('game-switcher');
  await expect(switcher).toBeVisible();
  await switcher.getByRole('button', { name: 'Game: Minecraft. Choose a game' }).click();
  await expect(switcher.getByRole('button', { name: 'Skyrim Special Edition', exact: true })).toBeVisible();
});

test('a game folder removed in Settings takes the game out of the switcher without a restart', async ({ page }) => {
  await installGamesMock(page, {
    replies: { ...BOOT_REPLIES, games_list: { games: [skyrim] } },
    settings: { active_game: 'minecraft' },
  });
  // The folder list is the same one the removal empties; it starts with the folder listed.
  await page.addInitScript((config) => {
    const tauri = (window as unknown as { __TAURI_INTERNALS__: { invoke: (c: string, a?: Record<string, unknown>) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const original = tauri.invoke;
    let present = true;
    tauri.invoke = (command: string, args: Record<string, unknown> = {}) => {
      if (command === 'games_discover') return Promise.resolve({ folders: present ? [{ path: config.path, present: true }] : [], warnings: [] });
      if (command === 'games_remove_folder') {
        present = false;
        return Promise.resolve(args.path);
      }
      if (command === 'games_list') return Promise.resolve({ games: present ? [config.game] : [] });
      return original(command, args);
    };
  }, { path: SKYRIM_PATH, game: skyrim });
  await page.goto('/');

  const switcher = page.getByTestId('game-switcher');
  await expect(switcher).toBeVisible();
  await switcher.getByRole('button', { name: 'Game: Minecraft. Choose a game' }).click();
  await switcher.getByRole('button', { name: 'Skyrim Special Edition', exact: true }).click();

  await page.getByRole('navigation', { name: 'Main navigation' }).getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tab', { name: 'Skyrim SE' }).click();
  await page.getByRole('tab', { name: 'Installs', exact: true }).click();
  await page.getByRole('button', { name: `Stop searching ${SKYRIM_PATH}` }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Stop searching', exact: true }).click();
  await expect(page.getByRole('status').filter({ hasText: 'Stopped searching' })).toBeVisible();

  // No installs left, so there is no second game to switch to.
  await expect(page.getByTestId('game-switcher')).toHaveCount(0);
});
