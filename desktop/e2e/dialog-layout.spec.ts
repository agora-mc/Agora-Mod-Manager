import { test, expect, type Page } from '@playwright/test';
import { expectNoUnmockedCommands, installGamesMock, OTHER_SLICES_REPLIES } from './support/games-mock';
import {
  CLASSIC_SCROLLBARS,
  classicScrollbarWidth,
  horizontalOverflow,
  useWideUbuntuFont,
} from './support/gtk-desktop';

test.use({ launchOptions: CLASSIC_SCROLLBARS });

/**
 * Dialogs must not scroll sideways.
 *
 * A full Ubuntu install showed a horizontal scrollbar in the create-instance dialog that the same
 * build does not show on Windows. The window is what differs: a GTK theme with classic
 * (non-overlay) scrollbars gives every scroll container a bar that takes 15px of its width, and
 * Ubuntu's UI font is wider than Segoe UI, so a row that only just fitted has less room than on
 * WebView2 — and because `overflow-y: auto` also makes the browser compute `overflow-x: auto`, the
 * spill becomes a visible bar inside the dialog.
 *
 * The row that spills is not a fixed width: it is one value that cannot be broken — an install
 * path, a file name, an instance name with no spaces — inside a grid whose implicit column was
 * floored at that value's width. `DialogContent` now forbids those two failures for every dialog,
 * and these tests keep it that way on a desktop that measures like the Ubuntu one.
 */

/** What the Minecraft app shell answers on the way to the Instances page. */
const MINECRAFT_BOOT = {
  ...OTHER_SLICES_REPLIES,
  get_windows_accent_color: null,
  get_registry_status: { has_cached_db: false, checked: true, message: 'Missing' },
  check_registry_update: { has_cached_db: false, checked: true, message: 'Missing' },
  list_instances: [],
  list_snapshots: [],
  get_lkg_marker: null,
  get_cached_all_updates: [],
  get_instance_detail: null,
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
  list_recently_deleted: [],
  list_instance_groups: [],
  games_list: { games: [] },
  list_manifest_loaders: ['fabric', 'forge', 'quilt'],
  list_manifest_mc_versions: ['1.21', '1.20.1'],
  list_loader_versions: [
    { loader: 'fabric', mc_version: '1.21', loader_version: '0.16.9', file_type: 'stable' },
  ],
  list_instance_templates: [],
};

/** A Steam library on Linux: the install path has no spaces, so it cannot wrap on its own. */
const LINUX_INSTALL_PATH = '/home/player/Games/SteamLibrary/steamapps/common/SkyrimSpecialEdition';

const SKYRIM_INSTALL = {
  installId: 'steam-489830',
  store: 'steam',
  name: 'Skyrim Special Edition',
  location: LINUX_INSTALL_PATH,
  storeVersion: '1.6.1170',
  storeBuild: null,
  addOnCount: 0,
  installBytes: null,
  runtime: {
    status: 'identified',
    runtime: { game: 'skyrim-se', store: 'steam', version: '1.6.1170', build: null },
    source: 'executable',
  },
};

const SKYRIM_BOOT = {
  ...MINECRAFT_BOOT,
  list_manifest_loaders: [],
  list_manifest_mc_versions: [],
  list_loader_versions: [],
  list_instance_templates: [],
  games_list: {
    games: [{ gameId: 'skyrim-se', name: 'Skyrim Special Edition', installs: [SKYRIM_INSTALL] }],
  },
};

/** The one instance the Minecraft Instances page lists, for its clone and delete dialogs. */
const MINECRAFT_INSTANCE = {
  instance_id: 'survival',
  name: 'Survival',
  minecraft_version: '1.21',
  loader: 'fabric',
  loader_version: '0.16.9',
  is_locked: false,
  last_launched_at: null,
};

/** The window sizes a laptop and a docked window give the app. Classic bars cost 15px each. */
const WINDOW_SIZES = [
  { width: 1280, height: 800 },
  { width: 1024, height: 700 },
  { width: 900, height: 640 },
];

async function start(page: Page, replies: Record<string, unknown>, game: string) {
  await installGamesMock(page, { replies, settings: { active_game: game } });
  await page.goto('/');
  await useWideUbuntuFont(page);
  await expect(classicScrollbarWidth(page)).resolves.toBeGreaterThan(0);
  await page.getByRole('navigation', { name: 'Main navigation' }).getByRole('button', { name: 'My Instances' }).click();
}

test.afterEach(async ({ page }) => {
  await expectNoUnmockedCommands(page);
});

for (const size of WINDOW_SIZES) {
  test(`the Minecraft create-instance dialog does not scroll sideways at ${size.width}x${size.height}`, async ({ page }) => {
    await page.setViewportSize(size);
    await start(page, MINECRAFT_BOOT, 'minecraft');

    await page.getByRole('button', { name: 'Create Instance' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText('Create Custom Instance')).toBeVisible();
    // The loader list arrives on its own, and it is the widest row in the dialog.
    await expect(dialog.locator('label', { hasText: 'Loader version' }).locator('select')).toHaveValue('0.16.9');

    expect(await horizontalOverflow(dialog), 'the dialog and its scrolling boxes').toEqual([]);
  });

  test(`a game's create-instance dialog does not scroll sideways at ${size.width}x${size.height}`, async ({ page }) => {
    await page.setViewportSize(size);
    await start(page, SKYRIM_BOOT, 'skyrim-se');

    await page.getByRole('button', { name: 'Create the first instance' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('heading', { name: 'New instance of Skyrim Special Edition' })).toBeVisible();
    // The unbreakable value is on screen: the install's path is the field's hint.
    await expect(dialog.getByText(LINUX_INSTALL_PATH)).toBeVisible();

    expect(await horizontalOverflow(dialog), 'the dialog and its scrolling boxes').toEqual([]);
  });
}

test('the clone dialog of an instance does not scroll sideways', async ({ page }) => {
  await page.setViewportSize({ width: 900, height: 640 });
  await start(page, { ...MINECRAFT_BOOT, list_instances: [MINECRAFT_INSTANCE] }, 'minecraft');

  await page.getByRole('button', { name: /^Clone/ }).first().click();
  const clone = page.getByRole('dialog');
  await expect(clone.getByRole('heading', { name: /clone/i })).toBeVisible();
  expect(await horizontalOverflow(clone), 'the clone dialog').toEqual([]);
});
