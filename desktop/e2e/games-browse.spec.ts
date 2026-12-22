import { test, expect, type Page } from '@playwright/test';
import { expectNoUnmockedCommands, installGamesMock, OTHER_SLICES_REPLIES, SETTINGS_PAGE_REPLIES } from './support/games-mock';

/**
 * A non-Minecraft game's Browse as a variant of Minecraft's: sort, category chips, "Only mods that
 * fit", the vote box on each card, the bulk selection bar, and each entry's own page with "What
 * Install will do". Every command is answered from a table; anything else fails the test.
 */

const NEXUS_ADDRESS = 'https://www.nexusmods.com/skyrimspecialedition/mods/32444?tab=files&file_id=468345&nmm=1';
const NEXUS_SKYUI = 'https://www.nexusmods.com/skyrimspecialedition/mods/12604';

const skyrim = {
  gameId: 'skyrim-se',
  name: 'Skyrim Special Edition',
  installs: [{
    installId: 'steam-489830',
    store: 'steam',
    name: 'Skyrim Special Edition',
    location: 'D:/Games/Skyrim Special Edition',
    storeVersion: '1.6.1170',
    storeBuild: null,
    addOnCount: 0,
    installBytes: null,
    runtime: {
      status: 'identified',
      runtime: { game: 'skyrim-se', store: 'steam', version: '1.6.1170', build: null },
      source: 'executable',
    },
  }],
};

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
  open_external_url: null,
  games_catalog_manual_download_lookup: null,
};

const shared = {
  author: 'Agora curators',
  status: 'active',
  contentType: 'mod',
  isImmune: false,
  curatorNote: null,
};

const skse = {
  ...shared,
  id: 'skse64',
  name: 'SKSE64',
  author: 'ianpatt',
  description: 'The Skyrim Script Extender: many mods need it.',
  downloadStrategy: 'github_release',
  pageUrl: 'https://github.com/ianpatt/skse64',
  upvotes: 41,
  downvotes: 2,
  netScore: 39,
  voteIssueNumber: 101,
  categories: [{ id: 'frameworks', community: false }],
  dateAdded: '2026-05-01',
  compatibility: [{ stores: ['steam', 'gog'], gameVersions: ['1.6.1170', '1.6.1179'], requires: [], asset: 'skse64_*.7z', downloadHint: null }],
};

const address = {
  ...shared,
  id: 'address-library',
  name: 'Address Library for SKSE Plugins',
  author: 'meh321',
  description: 'Version-independent addresses for SKSE plugins.',
  downloadStrategy: 'manual_link',
  pageUrl: NEXUS_ADDRESS,
  upvotes: 30,
  downvotes: 1,
  netScore: 29,
  voteIssueNumber: 102,
  curatorNote: 'Pick "All in one (1.6.x)" on the Files tab.',
  categories: [{ id: 'frameworks', community: false }, { id: 'utilities', community: true }],
  dateAdded: '2026-06-12',
  compatibility: [{
    stores: ['steam', 'gog'],
    gameVersions: ['1.6.*'],
    requires: [{ framework: 'skse', name: 'Skyrim Script Extender', minVersion: '2.2' }],
    asset: '*-32444-*.zip',
    downloadHint: null,
  }],
};

const skyui = {
  ...shared,
  id: 'skyui',
  name: 'SkyUI',
  author: 'SkyUI Team',
  description: 'A PC-friendly interface: searchable, sortable inventory and a mod configuration menu.',
  downloadStrategy: 'manual_link',
  pageUrl: NEXUS_SKYUI,
  upvotes: 25,
  downvotes: 4,
  netScore: 21,
  voteIssueNumber: 103,
  categories: [{ id: 'user-interface', community: false }, { id: 'menus', community: true }],
  dateAdded: '2026-11-20',
  compatibility: [{
    stores: ['steam', 'gog'],
    gameVersions: ['1.6.*'],
    requires: [{ framework: 'skse', name: 'Skyrim Script Extender', minVersion: '2.2' }],
    asset: 'SkyUI_5_2_SE-12604-*.7z',
    downloadHint: 'Pick the main file, SkyUI_5_2_SE.',
  }],
};

const ussep = {
  ...shared,
  id: 'ussep',
  name: 'Unofficial Skyrim Special Edition Patch',
  author: 'Arthmoor',
  description: 'Fixes thousands of bugs.',
  downloadStrategy: 'direct_hash',
  pageUrl: 'https://www.afkmods.com/index.php?/files/file/2617-unofficial-skyrim-special-edition-patch/',
  upvotes: 12,
  downvotes: 5,
  netScore: 7,
  voteIssueNumber: null,
  categories: [{ id: 'bug-fixes', community: false }],
  dateAdded: '2026-02-03',
  compatibility: [{ stores: ['gog'], gameVersions: ['1.5.97'], requires: [], asset: null, downloadHint: null }],
};

const listing = {
  entries: [ussep, skyui, skse, address],
  instances: [{ instanceId: 'inst-1', name: 'Skyrim Main' }],
};

const instanceCard = {
  instanceId: 'inst-1',
  gameId: 'skyrim-se',
  name: 'Skyrim Main',
  store: 'steam',
  version: '1.6.1170',
  pinned: true,
  deployment: null,
  lastLaunchedAt: null,
  lastPlayedAt: null,
  playTimeMs: 0,
  running: false,
  capabilities: { launch: true, stop: true, rename: true, clone: true, trash: true, openFolder: true, playTime: true },
};

const plan = (itemId: string, itemName: string, extra: Record<string, unknown>) => ({
  itemId,
  itemName,
  instanceId: 'inst-1',
  release: null,
  size: null,
  frameworks: [],
  unmetFrameworks: [],
  warnings: [],
  ...extra,
});

const skseUnmet = {
  framework: 'skse',
  name: 'Skyrim Script Extender',
  minVersion: '2.2',
  problem: 'absent',
  foundVersion: null,
  message: "This mod needs Skyrim Script Extender 2.2 or newer, and this instance doesn't have it. It probably won't work until you add it.",
  catalogEntry: { id: 'skse64', name: 'SKSE64' },
};

const placed = (itemId: string, itemName: string) => ({
  state: 'placed',
  ...plan(itemId, itemName, { source: 'GitHub ianpatt/skse64 release v2.2.6', fileName: 'skse64_2_02_06.7z' }),
  contentItemId: `content-${itemId}`,
  mountPath: 'Data',
  storedSize: 2048,
  hash: { sha256: 'ab'.repeat(32), verified: true, basis: 'GitHub published this SHA-256 for the asset', confirmedPast: null },
});

interface Rule {
  command: string;
  match?: Record<string, unknown>;
  reply?: unknown;
  error?: { code: string; message: string; coreCode?: string };
}

/** Answers commands by rule (matched on the request's fields), in front of the games mock. */
async function answerWith(page: Page, rules: Rule[]) {
  await page.addInitScript((list: Rule[]) => {
    const internals = (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (command: string, args?: Record<string, unknown>) => Promise<unknown> };
    }).__TAURI_INTERNALS__;
    const inner = internals.invoke;
    const calls: Array<{ command: string; args: Record<string, unknown> }> = [];
    (window as unknown as { __calls: typeof calls }).__calls = calls;
    internals.invoke = (command: string, args: Record<string, unknown> = {}) => {
      if (!command.startsWith('plugin:')) calls.push({ command, args });
      const body = (args.request ?? args) as Record<string, unknown>;
      const rule = list.find(
        (candidate) =>
          candidate.command === command
          && Object.entries(candidate.match ?? {}).every(([key, value]) => body[key] === value),
      );
      if (!rule) return inner(command, args);
      return rule.error ? Promise.reject(rule.error) : Promise.resolve(rule.reply);
    };
  }, rules);
}

async function calls(page: Page, command: string): Promise<Record<string, unknown>[]> {
  return page.evaluate(
    (name) => (window as unknown as { __calls: Array<{ command: string; args: Record<string, unknown> }> }).__calls
      .filter((call) => call.command === name)
      .map((call) => call.args),
    command,
  );
}

const DRY_RUNS: Rule[] = [
  {
    command: 'games_catalog_install',
    match: { entryId: 'skse64', dryRun: true },
    reply: { state: 'dry_run', ...plan('skse64', 'SKSE64', { source: 'GitHub ianpatt/skse64 release v2.2.6', fileName: 'skse64_2_02_06.7z', release: 'v2.2.6', size: 2_202_009 }) },
  },
  {
    command: 'games_catalog_install',
    match: { entryId: 'address-library', dryRun: true },
    reply: { state: 'dry_run', ...plan('address-library', 'Address Library for SKSE Plugins', { source: `the page at ${NEXUS_ADDRESS}`, fileName: '*-32444-*.zip', unmetFrameworks: [skseUnmet] }) },
  },
];

async function boot(page: Page, rules: Rule[] = [], replies: Record<string, unknown> = {}, sequences: Record<string, unknown[]> = {}) {
  await installGamesMock(page, {
    sequences,
    replies: {
      ...BOOT_REPLIES,
      games_list: { games: [skyrim] },
      games_catalog_list: listing,
      games_instance_list: { instances: [instanceCard] },
      ...replies,
    },
    settings: { active_game: 'skyrim-se' },
  });
  await answerWith(page, rules);
  await page.addInitScript(() => localStorage.setItem('agora-vote-explainer-acknowledged', '1'));
  await page.goto('/');
  await page.getByRole('navigation', { name: 'Main navigation' }).getByRole('button', { name: 'Browse' }).click();
  await expect(page.getByTestId('catalog-entry')).toHaveCount(4);
}

const titles = (page: Page) => page.getByTestId('catalog-entry').getByRole('heading').allTextContents();

test.afterEach(async ({ page }) => {
  await expectNoUnmockedCommands(page);
});

test.describe('a game’s Browse controls', () => {
  test('sorts by Best, by Name and by Newest, and keeps the choice for the game', async ({ page }) => {
    await boot(page);
    expect(await titles(page)).toEqual(['SKSE64', 'Address Library for SKSE Plugins', 'SkyUI', 'Unofficial Skyrim Special Edition Patch']);

    const sort = page.getByRole('combobox', { name: 'Sort' });
    await sort.selectOption('newest');
    await expect.poll(() => titles(page)).toEqual(['SkyUI', 'Address Library for SKSE Plugins', 'SKSE64', 'Unofficial Skyrim Special Edition Patch']);
    await sort.selectOption('name');
    await expect.poll(() => titles(page)).toEqual(['Address Library for SKSE Plugins', 'SKSE64', 'SkyUI', 'Unofficial Skyrim Special Edition Patch']);

    await page.reload();
    await page.getByRole('navigation', { name: 'Main navigation' }).getByRole('button', { name: 'Browse' }).click();
    await expect(page.getByRole('combobox', { name: 'Sort' })).toHaveValue('name');
  });

  test('filters by category and by what fits the instance, and has no Preview button', async ({ page }) => {
    await boot(page);
    const chips = page.getByRole('radiogroup', { name: 'Categories' });
    await chips.getByRole('radio', { name: 'Frameworks' }).click();
    await expect.poll(() => titles(page)).toEqual(['SKSE64', 'Address Library for SKSE Plugins']);
    await chips.getByRole('radio', { name: 'All' }).click();

    await page.getByRole('switch', { name: 'Only mods that fit Skyrim Main' }).click();
    await expect.poll(() => titles(page)).toEqual(['SKSE64', 'Address Library for SKSE Plugins', 'SkyUI']);
    await expect(page.getByText('Showing 3 of 4 mods.')).toBeVisible();

    await expect(page.getByRole('button', { name: 'Preview' })).toHaveCount(0);
    await expect(page.getByTestId('catalog-entry').first().getByTestId('vote-box')).toBeVisible();
  });

  test('a vote on a card, signed out, says how to sign in and asks GitHub nothing', async ({ page }) => {
    await boot(page);
    const card = page.getByTestId('catalog-entry').first();
    await card.getByRole('button', { name: 'Upvote SKSE64. 41 upvotes.' }).click();
    await expect(page.getByRole('alert').filter({ hasText: 'Sign in with GitHub in Settings to vote.' })).toBeVisible();
    await expect(card).toHaveAttribute('aria-pressed', 'false');
    expect(await calls(page, 'get_item_vote')).toEqual([]);
  });

  test('a vote on a card, signed in, reads the vote on the press and the mod page agrees', async ({ page }) => {
    await boot(
      page,
      [...DRY_RUNS],
      { get_auth_status: true, set_item_vote: { vote: 'upvote', conflicted: false } },
      // GitHub before the vote, then after it (the mod page reads it again when it opens).
      { get_item_vote: [{ vote: null, conflicted: false }, { vote: 'upvote', conflicted: false }] },
    );
    // Nothing asked GitHub while the list was drawn.
    expect(await calls(page, 'get_item_vote')).toEqual([]);

    const card = page.getByTestId('catalog-entry').first();
    const up = card.getByRole('button', { name: 'Upvote SKSE64. 41 upvotes.' });
    await up.click();
    await expect(up).toHaveAttribute('aria-pressed', 'true');
    await expect(card).toHaveAttribute('aria-pressed', 'false');
    expect(await calls(page, 'set_item_vote')).toEqual([{ itemId: 'skse64', vote: 'upvote' }]);

    await card.getByRole('button', { name: 'View Details' }).click();
    const community = page.getByTestId('game-mod-community');
    await expect(community.getByRole('button', { name: 'Upvote SKSE64. 41 upvotes.' })).toHaveAttribute('aria-pressed', 'true');
  });
});

test.describe('a game’s mod page', () => {
  test('opens from the title, says what Install will do for a GitHub entry, and Back keeps the search', async ({ page }) => {
    await boot(page, DRY_RUNS);
    await page.getByRole('textbox', { name: 'Search mods' }).fill('sk');
    await page.getByTestId('catalog-entry').getByRole('button', { name: 'SKSE64', exact: true }).click();

    const hero = page.getByTestId('game-mod-page');
    await expect(hero.getByRole('heading', { name: 'SKSE64', level: 2 })).toBeVisible();
    const box = page.getByTestId('install-plan');
    await expect(box).toContainText('For Skyrim Main.');
    await expect(box).toContainText('GitHub: ianpatt/skse64, release v2.2.6');
    await expect(box).toContainText('skse64_2_02_06.7z');
    await expect(box).toContainText('checks the download against the checksum GitHub publishes');
    await expect(box).toContainText('Nothing else: it works on its own.');

    await page.getByRole('button', { name: '← Back' }).click();
    await expect(page.getByRole('textbox', { name: 'Search mods' })).toHaveValue('sk');
  });

  test('opens at the top, and Back returns to the place in the list it was opened from', async ({ page }) => {
    await page.setViewportSize({ width: 1000, height: 600 });
    await boot(page, DRY_RUNS);
    const scrollTop = () => page.locator('main').first().evaluate((el) => el.scrollTop);
    const details = page.getByTestId('catalog-entry').filter({ hasText: 'Address Library for SKSE Plugins' })
      .getByRole('button', { name: 'View Details' });
    await details.scrollIntoViewIfNeeded();
    const before = await scrollTop();
    expect(before).toBeGreaterThan(200);

    await details.click();
    await expect(page.getByTestId('game-mod-page')).toBeVisible();
    await expect.poll(scrollTop).toBe(0);

    await page.getByRole('button', { name: '← Back' }).click();
    await expect(details).toBeVisible();
    await expect.poll(scrollTop).toBe(before);
  });

  test('a Nexus entry: no file pattern, no checksum published, and the framework it lacks opens its page', async ({ page }) => {
    await boot(page, DRY_RUNS);
    await page.getByTestId('catalog-entry').filter({ hasText: 'Address Library' }).getByRole('button', { name: 'View Details' }).click();

    const box = page.getByTestId('install-plan');
    await expect(box).toContainText('nexusmods.com. Agora doesn');
    await expect(box).not.toContainText('*-32444-*');
    await expect(box).toContainText('(a .zip file)');
    await expect(box).toContainText('No checksum published.');
    // The long address stays inside the box.
    const overflow = await box.evaluate((el) => el.scrollWidth - el.clientWidth);
    expect(overflow).toBeLessThanOrEqual(0);

    await expect(page.getByTestId('game-mod-agora')).toHaveCount(0);
    await page.getByRole('button', { name: 'Agora', exact: true }).click();
    await expect(page.getByTestId('game-mod-agora')).toContainText('All in one (1.6.x)');

    await box.getByRole('button', { name: 'Open SKSE64' }).click();
    await expect(page.getByTestId('game-mod-page').getByRole('heading', { name: 'SKSE64', level: 2 })).toBeVisible();
  });
});

test.describe('installing a selection', () => {
  test('direct downloads install in turn, a failure stays on its card, and Nexus dialogs open one at a time', async ({ page }) => {
    await boot(page, [
      {
        command: 'games_catalog_install',
        match: { entryId: 'ussep', dryRun: false },
        error: { code: 'core_failed', message: 'The download does not match the checksum the catalog lists.', coreCode: 'ERR_HASH_MISMATCH' },
      },
      { command: 'games_catalog_install', match: { entryId: 'skse64', dryRun: false }, reply: placed('skse64', 'SKSE64') },
    ]);
    const cards = page.getByTestId('catalog-entry');
    for (const index of [0, 1, 2, 3]) await cards.nth(index).click({ position: { x: 12, y: 12 } });
    await expect(page.getByTestId('catalog-selection-count')).toHaveText('4 selected');

    await page.getByRole('button', { name: 'Install 4 to Skyrim Main' }).click();

    const dialog = page.getByTestId('manual-download-dialog');
    await expect(dialog.getByTestId('manual-queue-position')).toHaveText('1 of 2 to download yourself');
    await expect(dialog).toContainText('Download Address Library for SKSE Plugins yourself');

    // Meanwhile the direct ones run, in list order, without waiting for the dialog.
    await expect.poll(async () => (await calls(page, 'games_catalog_install')).length).toBe(2);
    const order = (await calls(page, 'games_catalog_install')).map((args) => (args.request as { entryId: string }).entryId);
    expect(order).toEqual(['skse64', 'ussep']);

    await dialog.getByRole('button', { name: 'Skip' }).click();
    await expect(dialog).toContainText('Download SkyUI yourself');
    await expect(dialog.getByTestId('manual-queue-position')).toHaveText('2 of 2 to download yourself');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(page.getByTestId('manual-download-dialog')).toHaveCount(0);

    // The failed one says so on its own card; the other installed.
    await expect(cards.filter({ hasText: 'SKSE64' }).getByTestId('catalog-placed')).toContainText('Installed SKSE64 into Data.');
    await expect(cards.filter({ hasText: 'Unofficial Skyrim' }).getByRole('alert')).toContainText('does not match the checksum');
  });
});
