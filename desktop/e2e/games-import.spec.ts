import { test, expect, type Page } from '@playwright/test';
import { expectNoUnmockedCommands, installGamesMock, OTHER_SLICES_REPLIES, SETTINGS_PAGE_REPLIES } from './support/games-mock';

/**
 * The import slice's screens on a non-Minecraft game: the Mod Organizer 2 import dialog on the
 * Instances page, the curated items on the game's Browse page, and the Recovery page of the game's Settings. Every command is answered from
 * a table; anything else fails the test (see `support/games-mock.ts`).
 *
 * Commands whose reply depends on the request (a dry run and a real import share one command) are
 * answered by `answerWith`, which sits in front of the mock and matches on the request's fields.
 */

// One sidebar for every game: the same entries, and none of the game's own.
const GAME_NAV = [
  'Home',
  'Browse',
  'Library',
  'My Instances',
  'Community Governance',
  'Help & Guide',
  'Field Guide',
  'Living Background',
  'The Agora Difference',
  'Settings',
];

const skyrimInstall = {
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
};

const skyrim = {
  gameId: 'skyrim-se',
  name: 'Skyrim Special Edition',
  installs: [skyrimInstall],
};

/** The boot commands the shell answers with empty data. Shared by every test here. */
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
};

const setup = {
  iniPath: 'D:/Setups/MO2/ModOrganizer.ini',
  gameName: 'Skyrim Special Edition',
  profiles: ['Default'],
  modCount: 2,
  foundBy: 'the usual place (ModOrganizer folder)',
};

const plan = {
  kind: 'plan',
  setup: setup.iniPath,
  profile: 'Default',
  mo2GameName: 'Skyrim Special Edition',
  gameId: 'skyrim-se',
  installId: 'steam:489830',
  installLocation: 'D:/Games/Skyrim Special Edition',
  setupGamePath: 'D:/Games/Skyrim Special Edition',
  store: 'steam',
  instanceName: 'Default (MO2 import)',
  mods: [
    {
      line: 1,
      folder: 'SkyUI',
      enabled: true,
      files: 12,
      bytes: 2048,
      provenance: 'Nexus mod 3863 (not checked)',
      pluginFiles: ['SkyUI_SE.esp'],
      metaIniExcluded: true,
    },
    {
      line: 2,
      folder: 'Old Patch',
      enabled: false,
      files: 3,
      bytes: 512,
      provenance: 'No meta.ini',
      pluginFiles: [],
      metaIniExcluded: false,
    },
  ],
  modsEnabled: 1,
  modsDisabled: 1,
  files: 15,
  bytes: 2560,
  metaIniExcluded: 1,
  separators: 0,
  unmanaged: [],
  problems: [{ line: 9, entry: 'Ghost Mod', reason: 'the mod’s folder is missing from the mods folder; skipped' }],
  overwrite: { present: false, files: 0, bytes: 0, generated: [], restFiles: 0 },
  plugins: { kept: true, listed: 2, active: 1, locked: [], implicitSkipped: [], notes: [] },
  localSettings: false,
  inis: [],
  saves: { local: false, files: 0, bytes: 0, note: '' },
  warnings: [],
};

const importRun = {
  kind: 'run',
  instanceId: 'inst-9',
  instanceName: 'Default (MO2 import)',
  baseId: 'base-1',
  baseBuilt: true,
  storedMods: 2,
  contentLayers: 2,
  disabledLayers: 1,
  duplicates: [],
  generatedLayers: [],
  pluginsWritten: 2,
  pluginFindings: [],
  inisCopied: [],
  savesCopied: 0,
  savesSkippedExisting: 0,
  savesFolder: null,
  nextSteps: ['line 9: Ghost Mod was not imported: the mod’s folder is missing from the mods folder; skipped'],
};

const catalogEntry = {
  id: 'skse64',
  name: 'SKSE64',
  author: 'ianpatt',
  description: 'Script extender for Skyrim.',
  downloadStrategy: 'github_release',
  status: 'active',
  pageUrl: null,
  compatibility: [
    {
      stores: ['steam'],
      gameVersions: ['1.6.1170'],
      requires: [],
      asset: 'skse64_*.7z',
    },
  ],
};

const catalogListing = {
  entries: [catalogEntry],
  instances: [{ instanceId: 'inst-1', name: 'Skyrim Main' }],
};

const catalogPlan = {
  itemId: 'skse64',
  itemName: 'SKSE64',
  instanceId: 'inst-1',
  source: 'GitHub ianpatt/skse64 release 2.2.6',
  fileName: 'skse64_2_2_6.7z',
  release: '2.2.6',
  size: 2097152,
  frameworks: [],
  unmetFrameworks: [],
  warnings: [],
};

const manualEntry = {
  id: 'address-library',
  name: 'Address Library for SKSE Plugins',
  author: 'meh321',
  description: 'Version files for SKSE plugins.',
  downloadStrategy: 'manual_link',
  status: 'active',
  pageUrl: 'https://www.nexusmods.com/skyrimspecialedition/mods/32444',
  compatibility: [
    {
      stores: ['steam'],
      gameVersions: ['1.6.1170'],
      requires: [],
      asset: '*-32444-*.zip',
      downloadHint: 'Main file: All in one (1.6.x)',
    },
  ],
};

const manualPlan = {
  itemId: 'address-library',
  itemName: 'Address Library for SKSE Plugins',
  instanceId: 'inst-1',
  source: 'the page at https://www.nexusmods.com/skyrimspecialedition/mods/32444',
  fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
  release: null,
  size: 1024,
  frameworks: [],
  unmetFrameworks: [],
  warnings: [],
};

const DOWNLOADED_FILE = 'D:/Downloads/Address Library-32444-1.6.1170-1700000000.zip';

const verifiedHash = {
  sha256: 'ab'.repeat(32),
  verified: true,
  basis: 'GitHub published this SHA-256 for the asset',
  confirmedPast: null,
};

const unverifiedHash = {
  sha256: 'cd'.repeat(32),
  verified: false,
  basis: 'no published hash; the file is recorded as it is',
  confirmedPast: null,
};

const userFilesSession = {
  gameId: 'skyrim-se',
  store: 'steam',
  instanceId: 'inst-1',
  running: false,
  files: [
    { realPath: 'C:/Users/me/Documents/My Games/Skyrim Special Edition/Skyrim.ini', swapped: true },
  ],
};

interface Rule {
  command: string;
  /** Matched against the request's fields (or the arguments, for commands without `request`). */
  match?: Record<string, unknown>;
  reply?: unknown;
  error?: { code: string; message: string; coreCode?: string };
}

/**
 * Answers commands by rule, in front of the games mock. The first rule whose command and fields
 * match answers; anything else goes to the mock, which fails unmocked commands.
 */
async function answerWith(page: Page, rules: Rule[]) {
  await page.addInitScript((list: Rule[]) => {
    const internals = (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (command: string, args?: Record<string, unknown>) => Promise<unknown> };
    }).__TAURI_INTERNALS__;
    const inner = internals.invoke;
    internals.invoke = (command: string, args: Record<string, unknown> = {}) => {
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

async function boot(page: Page, rules: Rule[], replies: Record<string, unknown>) {
  await installGamesMock(page, {
    replies: { ...BOOT_REPLIES, games_list: { games: [skyrim] }, ...replies },
    settings: { active_game: 'skyrim-se' },
  });
  await answerWith(page, rules);
  await page.goto('/');
  await expect.poll(() => navLabels(page)).toEqual(GAME_NAV);
}

function sidebarNav(page: Page) {
  return page.getByRole('navigation', { name: 'Main navigation' });
}

/** "Import instances" on the game's Instances page. */
async function openImport(page: Page) {
  await sidebarNav(page).getByRole('button', { name: 'My Instances' }).click();
  await page.getByTestId('game-instances-tab').getByRole('button', { name: 'Import instances' }).click();
  await expect(page.getByTestId('game-import-dialog')).toBeVisible();
}

/** A page of the game's own section in Settings. */
async function openGameSettings(page: Page, name: string) {
  await sidebarNav(page).getByRole('button', { name: 'Settings' }).click();
  await page.getByRole('tab', { name: 'Skyrim SE' }).click();
  await page.getByRole('tab', { name, exact: true }).click();
}

async function navLabels(page: Page): Promise<string[]> {
  return (await sidebarNav(page).getByRole('button').allTextContents()).map((text) => text.trim());
}

test.afterEach(async ({ page }) => {
  await expectNoUnmockedCommands(page);
});

test.describe('Import dialog', () => {
  test('finds a setup, previews the profile, and imports it after confirming', async ({ page }) => {
    await boot(
      page,
      [
        { command: 'games_import_mo2', match: { dryRun: true }, reply: plan },
        { command: 'games_import_mo2', match: { dryRun: false }, reply: importRun },
      ],
      { games_import_mo2_scan: { setups: [setup], warnings: [] } },
    );

    await openImport(page);
    await expect(page.getByRole('heading', { name: 'Import from Mod Organizer 2' })).toBeVisible();
    await page.getByRole('list', { name: 'Setups found' }).getByRole('button', { name: 'Use this setup' }).click();

    await page.getByRole('button', { name: 'Preview the import' }).click();
    const preview = page.getByTestId('import-plan');
    await expect(preview.getByTestId('import-plan-mods')).toHaveText('1 enabled mod, 1 disabled mod');
    // Nothing is skipped silently: the skipped line and its reason are listed.
    await expect(page.getByTestId('import-plan-problems')).toContainText('Ghost Mod');
    await expect(page.getByTestId('import-plan-problems')).toContainText('folder is missing');

    await page.getByRole('button', { name: 'Import as a new instance' }).click();
    await page.getByRole('button', { name: 'Import profile', exact: true }).click();

    const done = page.getByTestId('import-done');
    await expect(done).toContainText('Imported as “Default (MO2 import)”');
    await expect(done).toContainText('2 mods stored');
    await expect(done).toContainText('Still to do');
    // The new instance is one step away, as a created one is.
    await expect(page.getByRole('button', { name: 'Open “Default (MO2 import)”' })).toBeVisible();
  });

  test('says so when no setup is found, and offers a folder to choose', async ({ page }) => {
    await boot(page, [], { games_import_mo2_scan: { setups: [], warnings: [] } });

    await openImport(page);
    await expect(page.getByTestId('import-empty')).toContainText('No Mod Organizer 2 setups were found');
    await expect(page.getByRole('button', { name: 'Choose a setup folder…' })).toBeVisible();
  });

  test('a setup search that fails shows the reason, not an empty list', async ({ page }) => {
    await boot(
      page,
      [{ command: 'games_import_mo2_scan', error: { code: 'core_failed', message: 'The drives could not be read.' } }],
      {},
    );

    await openImport(page);
    await expect(page.getByRole('alert')).toContainText('The drives could not be read.');
    await expect(page.getByTestId('import-empty')).toHaveCount(0);
    await expect(page.getByRole('button', { name: 'Look again' })).toBeEnabled();
  });

  test('a folder picker that fails says so instead of looking like a cancelled pick', async ({ page }) => {
    await boot(
      page,
      [{ command: 'pick_directory', error: { code: 'picker_failed', message: 'The folder picker could not open.' } }],
      { games_import_mo2_scan: { setups: [], warnings: [] } },
    );

    await openImport(page);
    await expect(page.getByTestId('import-empty')).toBeVisible();
    await page.getByRole('button', { name: 'Choose a setup folder…' }).click();
    await expect(page.getByRole('alert')).toContainText('The folder picker could not open.');
  });

  test('a profile from another game is previewed but cannot be imported here', async ({ page }) => {
    const fallout = {
      ...plan,
      gameId: 'fallout-4',
      mo2GameName: 'Fallout 4',
      installId: 'steam:489830',
      installLocation: 'D:/Games/Fallout 4',
      setupGamePath: 'D:/Games/Fallout 4',
      instanceName: 'Default (MO2 import)',
    };
    await boot(
      page,
      [{ command: 'games_import_mo2', match: { dryRun: true }, reply: fallout }],
      { games_import_mo2_scan: { setups: [setup], warnings: [] } },
    );

    await openImport(page);
    await page.getByRole('button', { name: 'Use this setup' }).click();
    await page.getByRole('button', { name: 'Preview the import' }).click();

    await expect(page.getByTestId('import-plan').getByRole('alert')).toContainText('not this game');
    await expect(page.getByRole('button', { name: 'Import as a new instance' })).toBeDisabled();
  });

  test('reports a partial Vortex batch and imports a single profile through the same dialog', async ({ page }) => {
    const vortexScan = {
      store: 'C:/Users/me/AppData/Roaming/Vortex/state.v2',
      games: [
        {
          vortexGame: 'vortextestgame',
          game: 'skyrim-se',
          gameName: 'Skyrim Special Edition',
          supported: true,
          reason: null,
          discoveredPath: 'D:/Games/Skyrim Special Edition',
          install: 'steam:489830',
          needsFolderAdd: false,
          detection: null,
          staging: 'C:/Users/me/AppData/Roaming/Vortex/vortextestgame/mods',
          stagingError: null,
          stagingMarker: true,
          mods: 1,
          profiles: [
            {
              id: 'p1',
              name: 'Main',
              modsEnabled: 1,
              modsTotal: 1,
              pluginsTxt: true,
              loadorderTxt: true,
              localSettings: false,
              localSaves: false,
            },
            {
              id: 'p2',
              name: 'Alt',
              modsEnabled: 1,
              modsTotal: 1,
              pluginsTxt: true,
              loadorderTxt: true,
              localSettings: false,
              localSaves: false,
            },
          ],
          manifestFound: true,
          manifestFiles: 1,
          manifestSearched: ['D:/Games/Skyrim Special Edition/Data/vortex.deployment.json'],
        },
      ],
      warnings: [],
    };
    const vortexPlan = {
      kind: 'plan',
      store: vortexScan.store,
      vortexGame: 'vortextestgame',
      gameId: 'skyrim-se',
      gameName: 'Skyrim Special Edition',
      profile: 'Main',
      instanceName: 'Main (Vortex import)',
      installId: 'steam:489830',
      installLocation: 'D:/Games/Skyrim Special Edition',
      wouldAddFolder: false,
      staging: vortexScan.games[0].staging,
      mods: [
        {
          modId: 'mod-a',
          name: 'Alpha Mod',
          version: '1.0',
          nexusModId: 101,
          nexusFileId: 11,
          folder: 'Alpha Folder',
          enabled: true,
          files: 2,
          bytes: 2048,
          provenance: 'Nexus mod 101 (not checked)',
        },
      ],
      modsEnabled: 1,
      modsDisabled: 0,
      modsLeftOut: [],
      files: 2,
      bytes: 2048,
      manifest: {
        path: 'D:/Games/Skyrim Special Edition/Data/vortex.deployment.json',
        found: true,
        files: 1,
        matched: 1,
        damaged: null,
        searched: ['D:/Games/Skyrim Special Edition/Data/vortex.deployment.json'],
      },
      order: ['mod-a'],
      disagreements: [{ file: 'shared.txt', manifestSupplied: 'Beta Mod', rulesSupply: 'Alpha Mod' }],
      plugins: { kept: true, listed: 1, active: 1, notes: [] },
      userlist: { path: null, rules: [], refused: [], notImported: [] },
      localSettings: false,
      inis: [],
      localSaves: false,
      saves: { local: false, files: 0, bytes: 0, note: '' },
      problems: [],
      warnings: [],
    };
    const vortexRun = {
      kind: 'run',
      instanceId: 'inst-10',
      instanceName: 'Main (Vortex import)',
      storedMods: 1,
      contentLayers: 1,
      disabledLayers: 0,
      duplicates: [],
      pluginsWritten: 1,
      pluginFindings: [],
      rulesAdded: 0,
      rulesRefused: [],
      inisCopied: [],
      savesCopied: 0,
      savesSkippedExisting: 0,
      savesFolder: null,
      nextSteps: ["Vortex's downloads were not copied; mods are stored as they are in the staging folder"],
    };
    const fidelityWarning = 'Main can only reproduce one of the crossed winners for Data/shared.txt';
    const externalSave = 'C:/Fixture/Saves/First.ess';
    await boot(
      page,
      [
        { command: 'games_import_vortex', match: { dryRun: true }, reply: vortexPlan },
        { command: 'games_import_vortex', match: { dryRun: false }, reply: vortexRun },
        {
          command: 'games_import_vortex_multi',
          match: { dryRun: true, mode: 'separate' },
          reply: {
            kind: 'plan', manager: 'vortex', grouping: 'separate', profiles: ['Main', 'Alt'],
            bytes: 2048, freeBytes: 8192, fits: true, plans: [], warnings: [fidelityWarning],
          },
        },
        {
          command: 'games_import_vortex_multi',
          match: { dryRun: false, mode: 'separate' },
          reply: {
            kind: 'run', instances: ['inst-9'], loadouts: [], warnings: [fidelityWarning],
            profiles: [
              { profile: 'Main', instance_id: 'inst-9', external_files_written: [externalSave] },
              { profile: 'Alt', instance_id: null, error: 'The staged mod disappeared', external_files_written: [] },
            ],
          },
        },
      ],
      { games_import_mo2_scan: { setups: [], warnings: [] }, games_import_vortex_scan: vortexScan },
    );

    await openImport(page);
    await page.getByRole('button', { name: 'Vortex', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Import from Vortex' })).toBeVisible();
    await page.getByTestId('multi-profile-Main').check();
    await page.getByTestId('multi-profile-Alt').check();
    await page.getByRole('button', { name: 'One instance per profile', exact: true }).click();
    await page.getByRole('button', { name: 'Preview the choice' }).click();
    await expect(page.getByTestId('multi-plan')).toContainText(fidelityWarning);
    await page.getByRole('button', { name: 'Import 2 profiles' }).click();
    await page.getByRole('button', { name: 'Import profiles', exact: true }).click();
    const batch = page.getByTestId('multi-run');
    await expect(batch).toContainText('Main imported as inst-9');
    await expect(batch.getByRole('alert')).toContainText('Alt failed. The staged mod disappeared');
    await expect(batch).toContainText(externalSave);
    await expect(batch).toContainText(fidelityWarning);

    await page.getByTestId('vortex-profile-p1').click();

    await expect(page.getByTestId('vortex-plan')).toBeVisible();
    await expect(page.getByTestId('vortex-plan-mods')).toContainText('1 enabled mod');
    await expect(page.getByTestId('vortex-plan-disagreements')).toContainText('shared.txt');

    await page.getByRole('button', { name: 'Import as a new instance' }).click();
    await page.getByRole('button', { name: 'Import profile', exact: true }).click();

    const done = page.getByTestId('vortex-run');
    await expect(done).toContainText('Imported as “Main (Vortex import)”');
    await expect(done).toContainText('1 mod stored');
  });

  test('a Vortex store Vortex is running on says to close Vortex first', async ({ page }) => {
    await boot(
      page,
      [
        {
          command: 'games_import_vortex_scan',
          error: {
            code: 'core_failed',
            message:
              'cannot read the Vortex state store: Vortex is running (it holds the lock on C:/Vortex/state.v2). Close Vortex completely, then try again',
          },
        },
      ],
      { games_import_mo2_scan: { setups: [], warnings: [] } },
    );

    await openImport(page);
    await page.getByRole('button', { name: 'Vortex', exact: true }).click();

    const error = page.getByTestId('vortex-scan-error');
    await expect(error).toContainText('Close Vortex first');
    await expect(error).toContainText('Close Vortex completely');
  });
});

test.describe('Browse curated items', () => {
  test('previews an entry, then installs it and says how its hash was checked', async ({ page }) => {
    await boot(
      page,
      [
        { command: 'games_catalog_install', match: { dryRun: true }, reply: { state: 'dry_run', ...catalogPlan } },
        {
          command: 'games_catalog_install',
          match: { dryRun: false },
          reply: {
            state: 'placed',
            ...catalogPlan,
            contentItemId: 'content-1',
            mountPath: 'Data',
            storedSize: 2097152,
            hash: verifiedHash,
          },
        },
      ],
      { games_catalog_list: catalogListing },
    );

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    const row = page.getByTestId('catalog-entry');
    await expect(row).toContainText('SKSE64');

    await row.getByRole('button', { name: 'Preview' }).click();
    await expect(page.getByTestId('catalog-preview')).toContainText('Nothing has been downloaded');

    await row.getByRole('button', { name: 'Install', exact: true }).click();
    await expect(page.getByTestId('catalog-placed')).toContainText('Installed SKSE64 into Data.');
    // One green line, and a check rather than a text tick.
    const hashHeadline = page.getByTestId('catalog-hash-headline');
    await expect(hashHeadline).toHaveText(/^Verified$/);
    await expect(hashHeadline.locator('svg')).toHaveCount(1);
    // The basis and the hash are behind "Details", collapsed to start with.
    await expect(page.getByTestId('catalog-hash')).not.toContainText('GitHub published this SHA-256');
    await page.getByTestId('catalog-hash').getByRole('button', { name: 'Details' }).click();
    await expect(page.getByTestId('catalog-hash')).toContainText('GitHub published this SHA-256');
    await expect(page.getByTestId('catalog-hash')).toContainText('sha-256 abababababababab…');
  });

  test('downloads a manual_link file itself: chooses it, sees no checksum, then installs', async ({ page }) => {
    await boot(
      page,
      [
        {
          command: 'games_catalog_install',
          match: { confirmNoChecksum: false },
          reply: {
            state: 'needs_checksum',
            itemId: manualEntry.id,
            itemName: manualEntry.name,
            pageUrl: manualEntry.pageUrl,
            asset: '*-32444-*.zip',
            fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
            hint: 'Main file: All in one (1.6.x)',
          },
        },
        {
          command: 'games_catalog_install',
          match: { confirmNoChecksum: true },
          reply: {
            state: 'placed',
            ...manualPlan,
            contentItemId: 'content-manual',
            mountPath: 'Data/SKSE/Plugins',
            storedSize: 1024,
            hash: unverifiedHash,
          },
        },
      ],
      {
        games_catalog_list: { entries: [manualEntry], instances: [{ instanceId: 'inst-1', name: 'Skyrim Main' }] },
        pick_open_file: DOWNLOADED_FILE,
        // Nothing has landed in Downloads yet, which is what the look answers until it has.
        games_catalog_manual_download_lookup: null,
        open_external_url: null,
      },
    );

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    const row = page.getByTestId('catalog-entry');
    await expect(row).toContainText('Address Library for SKSE Plugins');
    await row.getByRole('button', { name: 'Get from nexusmods.com' }).click();

    const dialog = page.getByTestId('manual-download-dialog');
    await expect(dialog).toContainText('Download Address Library for SKSE Plugins yourself');
    await expect(dialog).toContainText('which Agora doesn');
    await expect(dialog).toContainText('Main file: All in one (1.6.x)');
    const colors = await dialog.evaluate((el) => {
      const ps = Array.from(el.querySelectorAll('p'));
      const hint = ps.find((p) => p.textContent?.startsWith('Main file:'));
      const body = ps.find((p) => p.textContent?.includes('which Agora doesn'));
      return {
        hint: hint ? getComputedStyle(hint).color : null,
        body: body ? getComputedStyle(body).color : null,
        dialog: getComputedStyle(el).color,
      };
    });
    // The hint is the dialog's muted text, not the body text colour.
    expect(colors.hint).toBe(colors.body);
    expect(colors.hint).not.toBe(colors.dialog);
    // A stable frame: the dialog and its overlay have finished their opening animation.
    await page.addStyleTag({
      content:
        '*,*::before,*::after{animation-duration:0.001ms!important;transition-duration:0.001ms!important;transition-delay:0ms!important}',
    });
    await page.screenshot({ path: '.shots/manual-download-dialog.png' });

    // Open page starts the look in Downloads, and says so while it waits.
    await dialog.getByRole('button', { name: 'Open page' }).click();
    await expect(dialog).toContainText('Looking in your Downloads folder…');
    await expect(dialog).toContainText('Choose file…');

    await dialog.getByRole('button', { name: 'Choose file…' }).click();
    const notice = page.getByTestId('manual-no-checksum');
    await expect(notice).toContainText("doesn't publish a checksum");
    await page.screenshot({ path: '.shots/manual-no-checksum.png' });

    await dialog.getByRole('button', { name: 'Install', exact: true }).click();
    // Nothing left to say, so the dialog closes and the app's own toast says it.
    await expect(page.getByTestId('manual-download-dialog')).toHaveCount(0);
    await expect(page.getByText('Installed Address Library for SKSE Plugins.')).toBeVisible();
  });

  test('the manual-link card fits its host at the narrowest window', async ({ page }) => {
    await page.setViewportSize({ width: 900, height: 720 });
    await boot(page, [], {
      games_catalog_list: { entries: [manualEntry], instances: [{ instanceId: 'inst-1', name: 'Skyrim Main' }] },
    });

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    const row = page.getByTestId('catalog-entry');
    const button = row.getByRole('button', { name: 'Get from nexusmods.com' });
    await expect(button).toBeVisible();

    const card = await row.boundingBox();
    const label = await button.boundingBox();
    expect(card).not.toBeNull();
    expect(label).not.toBeNull();
    // The label wraps inside the card instead of spilling past its edge.
    expect(label!.x).toBeGreaterThanOrEqual(card!.x - 1);
    expect(label!.x + label!.width).toBeLessThanOrEqual(card!.x + card!.width + 1);

    await row.screenshot({ path: '.shots/manual-browse-card-narrow.png' });
  });

  test('a manually chosen file with the wrong name asks first, and installs anyway when told', async ({ page }) => {
    await boot(
      page,
      [
        {
          command: 'games_catalog_install',
          match: { confirmNoChecksum: false },
          reply: {
            state: 'wrong_file_name',
            itemId: manualEntry.id,
            itemName: manualEntry.name,
            pageUrl: manualEntry.pageUrl,
            asset: '*-32444-*.zip',
            fileName: 'Something Else.zip',
            hint: null,
          },
        },
        {
          command: 'games_catalog_install',
          match: { installAnyway: true },
          reply: {
            state: 'placed',
            ...manualPlan,
            fileName: 'Something Else.zip',
            contentItemId: 'content-manual',
            mountPath: 'Data',
            storedSize: 1024,
            hash: unverifiedHash,
          },
        },
      ],
      {
        games_catalog_list: { entries: [manualEntry], instances: [{ instanceId: 'inst-1', name: 'Skyrim Main' }] },
        pick_open_file: 'D:/Downloads/Something Else.zip',
      },
    );

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    await page.getByRole('button', { name: 'Get from nexusmods.com' }).click();
    await page.getByRole('button', { name: 'Choose file…' }).click();

    const notice = page.getByTestId('manual-wrong-name');
    await expect(notice).toContainText("This doesn't look like Address Library for SKSE Plugins's file.");
    await expect(notice).toContainText('Agora expected a name like *-32444-*.zip.');
    await page.screenshot({ path: '.shots/manual-wrong-name.png' });

    await page.getByRole('button', { name: 'Install anyway' }).click();
    await expect(page.getByTestId('manual-download-dialog')).toHaveCount(0);
    await expect(page.getByText('Installed Address Library for SKSE Plugins.')).toBeVisible();
  });

  test('a missing framework stops the install, names it, and goes on only when asked', async ({ page }) => {
    const unmet = {
      framework: 'skse',
      name: 'Skyrim Script Extender',
      minVersion: '2.2.6',
      problem: 'absent',
      foundVersion: null,
      message: "This mod needs Skyrim Script Extender 2.2.6 or newer, and this instance doesn't have it. It probably won't work until you add it.",
      catalogEntry: { id: 'skse64', name: 'SKSE64' },
    };
    const crashLogger = {
      ...catalogEntry,
      id: 'crash-logger',
      name: 'CrashLogger',
      compatibility: [
        { stores: ['steam'], gameVersions: ['1.6.1170'], requires: [{ framework: 'skse', name: 'Skyrim Script Extender', minVersion: '2.2.6' }], asset: 'CrashLogger-*.7z' },
      ],
    };
    const plan = { ...catalogPlan, itemId: 'crash-logger', itemName: 'CrashLogger', unmetFrameworks: [unmet] };
    await boot(
      page,
      [
        { command: 'games_catalog_install', match: { dryRun: true }, reply: { state: 'dry_run', ...plan } },
        {
          command: 'games_catalog_install',
          match: { dryRun: false, allowMissingFrameworks: true },
          reply: { state: 'placed', ...plan, contentItemId: 'content-4', mountPath: 'Data', storedSize: 2097152, hash: verifiedHash },
        },
        {
          command: 'games_catalog_install',
          match: { dryRun: false },
          error: { code: 'core_failed', message: 'CrashLogger needs SKSE.', coreCode: 'ERR_CATALOG_FRAMEWORK_MISSING' },
        },
      ],
      { games_catalog_list: { ...catalogListing, entries: [catalogEntry, crashLogger] } },
    );

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    const row = page.getByTestId('catalog-entry').filter({ hasText: 'CrashLogger' });
    await row.getByRole('button', { name: 'Install', exact: true }).click();

    const warning = row.getByTestId('catalog-unmet-frameworks');
    await expect(warning).toContainText('This mod needs Skyrim Script Extender 2.2.6 or newer');
    await expect(warning).toContainText("It probably won't work until you add it.");
    await expect(row.getByTestId('catalog-placed')).toHaveCount(0);

    await warning.getByRole('button', { name: 'Get SKSE64' }).click();
    await expect(page.getByTestId('catalog-entry').filter({ has: page.getByRole('heading', { name: 'SKSE64' }) }).getByRole('button', { name: 'Install', exact: true })).toBeFocused();

    await warning.getByRole('button', { name: 'Install anyway' }).click();
    await expect(row.getByTestId('catalog-placed')).toContainText('Installed CrashLogger into Data.');
    await expect(row.getByTestId('catalog-unmet-frameworks')).toContainText('Installed anyway, as you chose.');
  });

  test('an unverified file is never shown as verified', async ({ page }) => {
    await boot(
      page,
      [
        {
          command: 'games_catalog_install',
          match: { dryRun: false },
          reply: {
            state: 'placed',
            ...catalogPlan,
            contentItemId: 'content-2',
            mountPath: 'Data',
            storedSize: 2097152,
            hash: unverifiedHash,
          },
        },
      ],
      { games_catalog_list: catalogListing },
    );

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    await page.getByTestId('catalog-entry').getByRole('button', { name: 'Install', exact: true }).click();
    await expect(page.getByTestId('catalog-hash')).toContainText('Not verified: no published hash');
    await expect(page.getByTestId('catalog-hash')).not.toContainText('Verified:');
    // A warning keeps everything on show: the basis, the hash, and no Details button to hide it.
    await expect(page.getByTestId('catalog-hash')).toContainText('no published hash; the file is recorded as it is');
    await expect(page.getByTestId('catalog-hash')).toContainText('sha-256 cdcdcdcdcdcdcdcd');
    await expect(page.getByTestId('catalog-hash').getByRole('button', { name: 'Details' })).toHaveCount(0);
  });

  test('an archive with an installer opens the FOMOD wizard for that archive', async ({ page }) => {
    await boot(
      page,
      [
        {
          command: 'games_catalog_install',
          match: { dryRun: false },
          reply: {
            state: 'needs_installer',
            ...catalogPlan,
            contentItemId: 'content-3',
            storedSize: 2097152,
            hash: verifiedHash,
            reason: 'The archive has a FOMOD installer.',
            topLevel: ['fomod', 'Data'],
          },
        },
      ],
      {
        games_catalog_list: catalogListing,
        // The wizard reads its installer when it opens; an empty step list is enough to mount it.
        games_fomod_show: {
          installer: {
            itemId: 'content-3',
            title: 'SKSE64',
            author: null,
            version: null,
            description: null,
            requires: null,
            alwaysInstalledCount: 0,
            conditionalInstallCount: 0,
            steps: [],
          },
          suggestedChoices: null,
        },
      },
    );

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    await page.getByTestId('catalog-entry').getByRole('button', { name: 'Install', exact: true }).click();
    await expect(page.getByTestId('catalog-needs-installer')).toContainText('has an installer with questions');
    // The content slice's real wizard is mounted in place, in its own dialog.
    await expect(page.getByTestId('fomod-wizard')).toBeVisible();
  });

  test('an empty catalog points to Settings, where sources are added', async ({ page }) => {
    // The Plugins page also reads which plugin surfaces exist: none here.
    await boot(page, [], { games_catalog_list: { entries: [], instances: [] }, plugin_surfaces: [] });

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    await expect(page.getByTestId('catalog-empty')).toContainText('Nothing to browse for Skyrim SE yet');
    await page.getByTestId('catalog-empty').getByRole('button', { name: 'Open Settings > Plugins' }).click();
    await expect(page.getByRole('tab', { name: 'Plugins', selected: true })).toBeVisible();
  });

  test('an instance-less game says to create an instance first', async ({ page }) => {
    await boot(page, [], { games_catalog_list: { ...catalogListing, instances: [] } });

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    await expect(page.getByTestId('catalog-no-instance')).toContainText('Create an instance');
    await expect(page.getByTestId('catalog-entry').getByRole('button', { name: 'Install', exact: true })).toBeDisabled();
  });

  test('a catalog that fails to load says so and can be tried again', async ({ page }) => {
    await boot(
      page,
      [{ command: 'games_catalog_list', error: { code: 'bad_game', message: 'Agora does not support that game.' } }],
      {},
    );

    await sidebarNav(page).getByRole('button', { name: 'Browse' }).click();
    await expect(page.getByRole('alert')).toContainText('could not load the mods for Skyrim SE');
    await expect(page.getByRole('alert')).toContainText('Agora does not support that game.');
    await expect(page.getByTestId('catalog-empty')).toHaveCount(0);
  });
});

test.describe('Settings recovery', () => {
  test('lists a swapped session and puts its files back after confirming', async ({ page }) => {
    await boot(
      page,
      [
        {
          command: 'games_user_files_restore',
          reply: {
            gameId: 'skyrim-se',
            store: 'steam',
            instanceId: 'inst-1',
            files: [
              {
                realPath: 'C:/Users/me/Documents/My Games/Skyrim Special Edition/Skyrim.ini',
                changed: true,
                originalSha256: 'ef'.repeat(32),
                finalSha256: 'ef'.repeat(32),
              },
            ],
          },
        },
      ],
      { games_user_files_status: { sessions: [userFilesSession] } },
    );

    await openGameSettings(page, 'Recovery');
    const session = page.getByTestId('recovery-session');
    await expect(session).toContainText('steam copy of skyrim-se');
    await expect(session).toContainText('1 file(s), 1 swapped');

    await session.getByRole('button', { name: 'Put the files back' }).click();
    await page.getByRole('button', { name: 'Restore files', exact: true }).click();

    const restored = page.getByTestId('recovery-restored');
    await expect(restored).toContainText('Put back 1 file(s) from the instance inst-1.');
    await expect(restored).toContainText('Changed since the swap: C:/Users/me/Documents/My Games/Skyrim Special Edition/Skyrim.ini');
  });

  test('a session the game is still running on cannot be restored', async ({ page }) => {
    await boot(
      page,
      [],
      { games_user_files_status: { sessions: [{ ...userFilesSession, running: true }] } },
    );

    await openGameSettings(page, 'Recovery');
    const session = page.getByTestId('recovery-session');
    await expect(session).toContainText('Game is running');
    await expect(session.getByRole('button', { name: 'Put the files back' })).toHaveCount(0);
  });

  test('no swapped sessions says nothing needs recovering', async ({ page }) => {
    await boot(page, [], { games_user_files_status: { sessions: [] } });

    await openGameSettings(page, 'Recovery');
    await expect(page.getByTestId('recovery-empty')).toContainText('Nothing needs recovering');
  });

  test('a both-changed conflict offers the forced retry on a serialized IPC error', async ({ page }) => {
    await boot(
      page,
      [
        {
          command: 'games_user_files_restore',
          match: { force: false },
          error: {
            code: 'user_files_conflict',
            coreCode: 'ERR_USER_FILES_CONFLICT',
            // Deliberately unlike the old text-matching cue: only the structured code may decide.
            message: 'The two copies disagree.',
          },
        },
        {
          command: 'games_user_files_restore',
          match: { force: true },
          reply: {
            gameId: 'skyrim-se',
            store: 'steam',
            instanceId: 'inst-1',
            files: [
              {
                realPath: 'C:/Users/me/Documents/My Games/Skyrim Special Edition/Skyrim.ini',
                changed: true,
                originalSha256: 'ef'.repeat(32),
                finalSha256: 'ef'.repeat(32),
              },
            ],
          },
        },
      ],
      { games_user_files_status: { sessions: [userFilesSession] } },
    );

    await openGameSettings(page, 'Recovery');
    await page.getByTestId('recovery-session').getByRole('button', { name: 'Put the files back' }).click();
    await page.getByRole('button', { name: 'Restore files', exact: true }).click();

    await expect(page.getByRole('dialog')).toContainText('Both copies changed');
    await page.getByRole('button', { name: 'Restore anyway' }).click();
    await expect(page.getByTestId('recovery-restored')).toContainText('Put back 1 file(s)');
  });

  test('a restore that fails shows the reason and leaves the session in place', async ({ page }) => {
    await boot(
      page,
      [{ command: 'games_user_files_restore', error: { code: 'core_failed', message: 'The backup no longer matches.' } }],
      { games_user_files_status: { sessions: [userFilesSession] } },
    );

    await openGameSettings(page, 'Recovery');
    await page.getByTestId('recovery-session').getByRole('button', { name: 'Put the files back' }).click();
    await page.getByRole('button', { name: 'Restore files', exact: true }).click();

    await expect(page.getByTestId('recovery-session').getByRole('alert')).toContainText('The backup no longer matches.');
    await expect(page.getByTestId('recovery-session')).toContainText('steam copy of skyrim-se');
  });
});
