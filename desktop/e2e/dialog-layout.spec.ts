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

/*
 * A 1280x800 window at the app's 150% text size is an 853x533 CSS viewport: that is the laptop the
 * blind test ran on, and the size at which the Skyrim add-on's consent card hid its own Cancel.
 * Every consent and confirmation surface has to fit there, with long content scrolling inside it.
 *
 * `--font-scale` already defaults to 1.5, so the text size here is the app's default; the wide
 * Ubuntu font and classic scrollbars are the rest of that machine.
 */
const LAPTOP_AT_150_PERCENT = { width: 853, height: 533 };

/** The Skyrim plugin "More games" offers, and the consent its install asks for. */
const SKYRIM_ADD_ON = {
  id: 'agora.skyrim',
  name: 'Skyrim Special Edition',
  description: 'Adds Skyrim Special Edition to Agora.',
  gameIds: ['skyrim-se'],
  version: '1.0.0',
  previousVersion: null,
  sizeBytes: 1024,
  minAgoraVersion: '1.0.0',
  state: 'notInstalled',
  installedVersion: null,
  canRollBack: false,
  installedStatus: null,
  problem: null,
};

/** What the add-on may do: the list that made the card tall as well as wide. */
const SKYRIM_CONSENT = {
  manifest: {
    manifest: 1,
    id: 'agora.skyrim',
    name: 'Skyrim Special Edition',
    version: '1.0.0',
    description:
      'Adds Skyrim Special Edition: its game definition, its load order, its save locations and the tools it runs before a launch.',
    license: 'MIT',
    network: { hosts: ['nexusmods.com', 'bethesda.net'] },
    withoutCode: 'The load order sorter and the save converter would be unavailable.',
  },
  runsCode: true,
  official: true,
  requiredCapabilities: [
    { name: 'game:define', summary: 'Add a game to Agora', isMutating: false },
    { name: 'instance:read', summary: "Read this instance's files", isMutating: false },
    { name: 'instance:write', summary: "Change this instance's files", isMutating: true },
  ],
  optionalCapabilities: [
    { name: 'network:fetch', summary: 'Download its own data', isMutating: false },
  ],
  unsupportedCapabilities: [],
  replacesVersion: null,
  addedCapabilities: [],
  addedHosts: [],
  alsoInstalls: [
    {
      manifest: {
        manifest: 1,
        id: 'agora.creation-engine',
        name: 'Creation Engine',
        version: '1.0.0',
        description: 'The engine support Skyrim Special Edition is built on.',
        license: 'MIT',
      },
      runsCode: false,
      official: true,
      requiredCapabilities: [
        { name: 'game:define', summary: 'Add a game to Agora', isMutating: false },
      ],
      optionalCapabilities: [],
      unsupportedCapabilities: [],
      replacesVersion: null,
      addedCapabilities: [],
      addedHosts: [],
    },
  ],
};

test('the add-on consent card keeps its buttons on screen at a 1280x800 window with 150% text', async ({
  page,
}) => {
  await page.setViewportSize(LAPTOP_AT_150_PERCENT);
  await installGamesMock(page, {
    replies: {
      ...MINECRAFT_BOOT,
      list_official_plugins: { plugins: [SKYRIM_ADD_ON], unavailableReason: null },
      // Home asks what the add-on wants before it installs it.
      install_official_plugin: { outcome: 'needsConsent', preview: SKYRIM_CONSENT },
    },
    settings: { active_game: 'minecraft' },
  });
  await page.goto('/');
  await useWideUbuntuFont(page);

  const card = page.getByTestId('more-games');
  await card.getByRole('button', { name: 'Install Skyrim Special Edition' }).click();

  // The three answers are the decision, so all three have to be inside the window, not merely in
  // the document: a row that cannot wrap put Cancel past the right edge, where it cannot be clicked.
  for (const label of [/allow code/, /without running code/, /^Cancel$/]) {
    const button = card.getByRole('button', { name: label });
    await expect(button, `the consent card's "${label}" answer`).toBeVisible();
    const box = await button.boundingBox();
    expect(box, `a box for ${label}`).not.toBeNull();
    expect(box!.x, `left edge of ${label}`).toBeGreaterThanOrEqual(0);
    expect(box!.x + box!.width, `right edge of ${label}`).toBeLessThanOrEqual(
      LAPTOP_AT_150_PERCENT.width,
    );
  }

  // Nothing inside the card scrolls sideways with the wide font and classic scrollbars.
  expect(await horizontalOverflow(card), 'the More games card').toEqual([]);
});

test('the create-instance dialog fits the window and its buttons are reachable at a 1280x800 window with 150% text', async ({
  page,
}) => {
  await page.setViewportSize(LAPTOP_AT_150_PERCENT);
  await start(page, MINECRAFT_BOOT, 'minecraft');

  await page.getByRole('button', { name: 'Create Instance' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByText('Create Custom Instance')).toBeVisible();

  // The dialog is inside the window. A dialog taller than the window is unreachable at its end:
  // the page behind it cannot scroll.
  const box = await dialog.boundingBox();
  expect(box, 'a box for the dialog').not.toBeNull();
  expect(box!.y, 'top edge of the dialog').toBeGreaterThanOrEqual(0);
  expect(box!.y + box!.height, 'bottom edge of the dialog').toBeLessThanOrEqual(
    LAPTOP_AT_150_PERCENT.height,
  );

  // ...and its content scrolls inside it, so its own buttons can still be brought into view.
  const create = dialog.getByRole('button', { name: 'Create', exact: true });
  await create.scrollIntoViewIfNeeded();
  await expect(create).toBeVisible();
  const createBox = await create.boundingBox();
  expect(createBox!.y + createBox!.height, 'bottom edge of the dialog button').toBeLessThanOrEqual(
    LAPTOP_AT_150_PERCENT.height,
  );
  expect(await horizontalOverflow(dialog), 'the create-instance dialog').toEqual([]);
});

/**
 * The shared primitive, not one dialog: a confirmation has no height of its own to cap, so the
 * height cap and the footer that stays put have to come from `DialogContent` and `DialogFooter`.
 * Without them a confirm whose body grows (the unverified-install consent lists every file) runs
 * past the bottom of the window, and its Cancel goes with it.
 */
test('every dialog caps its height to the window and keeps its buttons in view', async ({ page }) => {
  await page.setViewportSize(LAPTOP_AT_150_PERCENT);
  await start(page, { ...MINECRAFT_BOOT, list_instances: [MINECRAFT_INSTANCE] }, 'minecraft');

  await page.getByRole('button', { name: /^Delete/ }).first().click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: /delete/i })).toBeVisible();

  // The cap is the primitive's, so it applies to a dialog that asks for nothing: 16rem of gutter
  // on each side would still leave it inside the window.
  const capped = await dialog.evaluate((element) => {
    const style = getComputedStyle(element);
    return { maxHeight: style.maxHeight, position: style.position };
  });
  expect(capped.maxHeight, 'a dialog with no height of its own still caps to the window').not.toBe(
    'none',
  );
  const limit = Number.parseFloat(capped.maxHeight);
  expect(limit).toBeLessThanOrEqual(LAPTOP_AT_150_PERCENT.height);

  // The answers stay on screen while the body scrolls.
  const footer = dialog.locator('> div').last();
  expect(await footer.evaluate((element) => getComputedStyle(element).position)).toBe('sticky');

  const cancel = await dialog.getByRole('button', { name: 'Cancel' }).boundingBox();
  expect(cancel!.y + cancel!.height, 'bottom edge of Cancel').toBeLessThanOrEqual(
    LAPTOP_AT_150_PERCENT.height,
  );
});
