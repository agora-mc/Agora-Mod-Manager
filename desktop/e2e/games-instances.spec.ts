import { test, expect, type Page } from '@playwright/test';
import { expectNoUnmockedCommands, installGamesMock } from './support/games-mock';

/**
 * The instances slice (MASTER_SPEC §26.14): the Instances tab's cards, create and delete, and an
 * instance's Overview with its launch checks, deployment choice and launch. Every command these
 * tests reach is answered from the table; anything else fails the test.
 */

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

const capabilities = {
  launch: true,
  stop: true,
  rename: true,
  clone: true,
  trash: true,
  openFolder: true,
  playTime: true,
};

const grounded = {
  instanceId: 'grounded-1',
  gameId: 'skyrim-se',
  name: 'Grounded',
  store: 'steam',
  version: '1.6.1170',
  pinned: true,
  deployment: null,
  lastLaunchedAt: '2026-10-20 18:30:00',
  lastPlayedAt: '2026-10-20 18:30:00',
  playTimeMs: 7_200_000,
  running: false,
  capabilities,
};

const modded = {
  instanceId: 'modded-2',
  gameId: 'skyrim-se',
  name: 'Modded',
  store: 'steam',
  version: '1.6.1170',
  pinned: false,
  deployment: 'links',
  lastLaunchedAt: null,
  lastPlayedAt: null,
  playTimeMs: 0,
  running: false,
  capabilities,
};

const groundedDetail = {
  instanceId: 'grounded-1',
  gameId: 'skyrim-se',
  gameName: 'Skyrim Special Edition',
  name: 'Grounded',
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
  lastLaunchedAt: '2026-10-20 18:30:00',
  lastPlayedAt: '2026-10-20 18:30:00',
  playTimeMs: 7_200_000,
  running: false,
  capabilities,
};

const extenderFinding = {
  kind: 'framework',
  blocks: true,
  title: 'Script extender',
  detail: 'It needs skse64_1_6_1170.dll, but the game has skse64_1_5_97.dll.',
  why: 'A framework built for another game version often stops the game from starting, or makes it crash.',
  repair: 'Install the extender build for 1.6.1170.',
};

const blockedCheck = {
  instanceId: 'grounded-1',
  checked: true,
  status: 'findings',
  findings: [extenderFinding],
  passed: [],
};

const cleanCheck = {
  instanceId: 'grounded-1',
  checked: true,
  status: 'ok',
  findings: [],
  passed: [],
};

/** The boot commands the shell answers with empty data. Shared by every test here. */
const BOOT_REPLIES = {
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
  // The wrapper's last run. The mock platform is Windows, where the wrapper does not run, so the
  // instance page draws nothing for it.
  games_instance_last_wrap: {
    supported: false,
    at: null,
    startedOnly: false,
    modsApplied: true,
    mechanism: '',
    note: null,
    entry: null,
  },
};

/** Starts the app on Skyrim (its Home), then opens its Instances tab, with the given command answers. */
async function boot(page: Page, replies: Record<string, unknown>, sequences?: Record<string, unknown[]>) {
  await installGamesMock(page, {
    replies: { ...BOOT_REPLIES, games_list: { games: [skyrim] }, ...replies },
    sequences,
    settings: { active_game: 'skyrim-se' },
  });
  await page.goto('/');
  await expect(page.getByTestId('game-home-page')).toBeVisible();
  await page.getByRole('navigation', { name: 'Main navigation' }).getByRole('button', { name: 'My Instances' }).click();
  await expect(page.getByTestId('game-instances-tab')).toBeVisible();
}

function cardFor(page: Page, name: string) {
  return page.getByTestId('instance-card').filter({ has: page.getByRole('heading', { name, exact: true }) });
}

test.afterEach(async ({ page }) => {
  await expectNoUnmockedCommands(page);
});

test('the Instances tab shows each instance as a card with its runtime, pinning and deployment', async ({ page }) => {
  await boot(page, { games_instance_list: { instances: [grounded, modded] } });

  const cards = page.getByTestId('instance-card');
  await expect(cards).toHaveCount(2);

  await expect(cardFor(page, 'Grounded')).toContainText('Steam 1.6.1170');
  await expect(cardFor(page, 'Grounded')).toContainText('Pinned base');
  await expect(cardFor(page, 'Grounded')).toContainText('Automatic');

  await expect(cardFor(page, 'Modded')).toContainText('Runs from install');
  await expect(cardFor(page, 'Modded')).toContainText('Linked files');
  await expect(cardFor(page, 'Modded')).toContainText('Never');
});

test('a card offers Launch, Edit, Clone and Delete, and no button for what the instance cannot do', async ({ page }) => {
  await boot(page, {
    games_instance_list: {
      instances: [grounded, { ...modded, capabilities: { ...capabilities, clone: false, launch: false } }],
    },
  });

  const card = cardFor(page, 'Grounded');
  await expect(card.getByRole('button')).toHaveText(['Launch', 'Edit', 'Clone', 'Delete']);
  await expect(card).toContainText('2 h played');
  await expect(cardFor(page, 'Modded').getByRole('button')).toHaveText(['Edit', 'Delete']);
  await expect(card.getByRole('button', { name: 'Open', exact: true })).toHaveCount(0);
  await expect(page.getByTestId('game-instances-tab').getByRole('heading', { name: 'Instances', exact: true })).toBeVisible();
  await expect(page.getByText('2 instances', { exact: true })).toBeVisible();
});

test('a running instance offers Stop, which asks first and then stops the game', async ({ page }) => {
  await boot(page, { games_instance_list: { instances: [{ ...grounded, running: true }] } });

  const card = cardFor(page, 'Grounded');
  await expect(card.getByRole('button', { name: /Launch/ })).toHaveCount(0);
  await card.getByRole('button', { name: 'Stop Grounded' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog).toContainText('Anything you have not saved in the game is lost.');
  await dialog.getByRole('button', { name: 'Stop the game' }).click();
  await expect(page.getByRole('status').filter({ hasText: 'Grounded was stopped.' })).toBeVisible();
});

test('Clone leaves the saves behind by default and names the copy', async ({ page }) => {
  await boot(page, { games_instance_list: { instances: [grounded] } });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Clone Grounded' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('switch', { name: 'Also copy saves' })).toHaveAttribute('aria-checked', 'false');
  await expect(dialog.getByRole('textbox')).toHaveValue('Copy of Grounded');
  await dialog.getByRole('button', { name: 'Clone', exact: true }).click();
  await expect(page.getByRole('status').filter({ hasText: 'Made Copy of Grounded, a copy of Grounded.' })).toBeVisible();
});

test('a deleted instance waits in Recently deleted, which can be emptied', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_delete: { instanceId: 'grounded-1', orphanedBase: null, leftInPlace: null, trashEntryId: 'entry-1' },
    games_instance_deleted_list: {
      entries: [{
        entryId: 'entry-0',
        instanceId: 'old-1',
        gameId: 'skyrim-se',
        name: 'Old setup',
        deletedAt: '2026-11-01T10:00:00Z',
        expiresAt: '2026-11-15T10:00:00Z',
        sizeBytes: 5 * 1024 ** 2,
      }],
      retentionDays: 14,
    },
  });

  const region = page.getByRole('region', { name: 'Recently deleted' });
  await expect(region).toContainText('Old setup');
  await expect(region).toContainText('stay here for 14 days');

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Delete Grounded' }).click();
  const confirm = page.getByRole('dialog');
  await expect(confirm).toContainText('restore it for 14 days');
  await confirm.getByRole('button', { name: 'Delete instance' }).click();
  await expect(page.getByRole('status').filter({ hasText: 'Grounded was moved to Recently deleted.' })).toBeVisible();

  await region.getByRole('button', { name: 'Empty' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Empty' }).click();
  await expect(page.getByRole('dialog')).toHaveCount(0);
});

test('a launch from the card that the checks refused starts nothing and leads to the instance page', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_get: groundedDetail,
    games_instance_check: blockedCheck,
    games_instance_launch: {
      status: 'refused',
      pid: null,
      deployment: null,
      notice: null,
      findings: [extenderFinding],
      reason: null,
      next: null,
    },
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Launch Grounded' }).click();
  const banner = cardFor(page, 'Grounded').getByTestId('card-launch-refused');
  await expect(banner).toContainText('Nothing was started.');
  await banner.getByRole('button', { name: 'Review Grounded' }).click();

  // The page shows the same launch's answer, where the checks and launch-anyway live.
  await expect(page.getByTestId('instance-hero').getByRole('heading', { name: 'Grounded', exact: true })).toBeVisible();
  await expect(page.getByRole('alert').filter({ hasText: 'The launch was stopped by these checks' })).toBeVisible();
  await expect(page.getByRole('button', { name: '← Instances' })).toBeVisible();
});

test('an empty game says what to do next, and the first instance is one button away', async ({ page }) => {
  await boot(page, { games_instance_list: { instances: [] } });

  await expect(page.getByTestId('instances-empty')).toContainText('No instances yet');
  await expect(page.getByRole('button', { name: 'Create the first instance' })).toBeVisible();
});

test('a list that does not come back says so, and can be tried again', async ({ page }) => {
  // `null` is not a list: the page must show the failure, not "no instances".
  await boot(page, { games_instance_list: null });

  const alert = page.getByRole('alert').filter({ hasText: 'The instances could not be loaded' });
  await expect(alert).toContainText('The instances could not be loaded');
  await expect(alert).toContainText('games_instance_list did not return what the Instances page expects.');
  await expect(page.getByTestId('instances-empty')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Try again' })).toBeVisible();
});

test('an instance opens to its Overview, where a framework that does not match blocks the launch', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_get: groundedDetail,
    games_instance_check: blockedCheck,
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Edit Grounded' }).click();

  await expect(page.getByTestId('instance-hero').getByRole('heading', { name: 'Grounded', exact: true })).toBeVisible();
  await expect(page.getByTestId('frameworks-status')).toHaveText('Do not match this game version');
  await expect(page.getByTestId('check-finding')).toHaveAttribute('data-blocks', 'true');
  await expect(page.getByTestId('check-finding')).toContainText('Stops the launch');
  await expect(page.getByTestId('check-finding')).toContainText('Install the extender build for 1.6.1170.');
  await expect(page.getByRole('button', { name: 'Launch Grounded' })).toBeEnabled();
  // No deployment recorded means automatic, so that is the choice the page shows as pressed.
  await expect(page.getByRole('button', { name: 'Automatic' })).toHaveAttribute('aria-pressed', 'true');
  await expect(page.getByRole('button', { name: 'Linked files' })).toHaveAttribute('aria-pressed', 'false');
});

test('a framework a mod still needs is reported, and does not read as all clear or stop the launch', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_get: groundedDetail,
    games_instance_check: {
      ...cleanCheck,
      status: 'warnings',
      findings: [
        {
          kind: 'framework',
          blocks: false,
          title: 'Skyrim Script Extender',
          detail: "CrashLogger needs Skyrim Script Extender 2.2.6 or newer, and this instance doesn't have it. It probably won't work until you add it.",
          why: 'A mod that is missing what it needs usually does nothing, or stops the game from starting.',
          repair: 'Install SKSE64 from "Browse".',
        },
      ],
    },
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Edit Grounded' }).click();

  await expect(page.getByTestId('frameworks-status')).toHaveText('Need a look: see the checks');
  await expect(page.getByTestId('check-finding')).toHaveAttribute('data-blocks', 'false');
  await expect(page.getByTestId('check-finding')).toContainText('CrashLogger needs Skyrim Script Extender');
  await expect(page.getByTestId('check-finding')).not.toContainText('Stops the launch');
  await expect(page.getByRole('button', { name: 'Launch Grounded' })).toBeEnabled();
});

test('a clean check says so, and a launch the checks refused starts nothing and offers launch-anyway only under advanced options', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_get: groundedDetail,
    games_instance_check: cleanCheck,
    games_instance_launch: {
      status: 'refused',
      pid: null,
      deployment: null,
      notice: null,
      findings: [extenderFinding],
      reason: null,
      next: null,
    },
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Edit Grounded' }).click();
  await expect(page.getByTestId('frameworks-status')).toHaveText('Match this game version');

  await page.getByRole('button', { name: 'Launch Grounded' }).click();
  await expect(page.getByRole('alert').filter({ hasText: 'The launch was stopped by these checks' })).toContainText('Nothing was started.');
  await expect(page.getByRole('checkbox', { name: /Launch anyway/ })).toHaveCount(0);

  await page.getByRole('button', { name: 'Advanced options' }).click();
  const anyway = page.getByRole('checkbox', { name: /Launch anyway/ });
  await expect(anyway).not.toBeChecked();
  await expect(page.getByText('Use this only when you know why a check is wrong.')).toBeVisible();
});

test('an ask-mode before-launch tool is offered first, and Run and launch answers it', async ({ page }) => {
  const asked = {
    status: 'before_launch_needed',
    pid: null,
    deployment: null,
    notice: null,
    findings: [],
    reason: null,
    next: null,
    beforeLaunch: [{ tool: 'deploy', name: 'REDmod deploy', mode: 'ask', reason: 'it has never run here' }],
    beforeLaunchFailure: null,
  };
  const launched = {
    status: 'launched',
    pid: 4242,
    deployment: 'links',
    notice: null,
    findings: [],
    reason: null,
    next: null,
    beforeLaunch: [],
    beforeLaunchFailure: null,
  };
  await boot(
    page,
    {
      games_instance_list: { instances: [grounded] },
      games_instance_get: groundedDetail,
      games_instance_check: cleanCheck,
    },
    { games_instance_launch: [asked, launched] },
  );
  await page.evaluate(() => {
    const target = window as unknown as {
      __TAURI_INTERNALS__: { invoke: (command: string, args?: Record<string, unknown>) => Promise<unknown> };
      __launchCalls?: Record<string, unknown>[];
    };
    const inner = target.__TAURI_INTERNALS__.invoke;
    target.__launchCalls = [];
    target.__TAURI_INTERNALS__.invoke = (command: string, args: Record<string, unknown> = {}) => {
      if (command === 'games_instance_launch') target.__launchCalls?.push(args);
      return inner(command, args);
    };
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Edit Grounded' }).click();
  await page.getByRole('button', { name: 'Launch Grounded' }).click();

  const dialog = page.getByTestId('before-launch-question');
  await expect(dialog).toContainText('REDmod deploy should run first');
  await expect(dialog).toContainText('It hasn’t run for this instance yet.');
  await dialog.getByRole('button', { name: 'Run and launch' }).click();

  await expect(page.getByRole('status').filter({ hasText: 'The game is starting (process 4242)' })).toBeVisible();
  const calls = await page.evaluate(() => (window as unknown as { __launchCalls: Record<string, unknown>[] }).__launchCalls);
  // The launch options travel grouped under `options` (one Tauri argument).
  const last = calls[calls.length - 1]?.options as Record<string, unknown> | undefined;
  expect(last?.beforeLaunch).toEqual({ deploy: 'run' });
});

test('when the virtual file system will not start, the page asks before it runs from linked files', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_get: groundedDetail,
    games_instance_check: cleanCheck,
    games_instance_launch: {
      status: 'vfs_unavailable',
      pid: null,
      deployment: null,
      notice: null,
      findings: [],
      reason: 'the virtual file system driver is not installed',
      next: 'links',
    },
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Edit Grounded' }).click();
  await page.getByRole('button', { name: 'Launch Grounded' }).click();

  const question = page.getByTestId('vfs-question');
  await expect(question).toContainText('The virtual file system could not start.');
  await expect(question).toContainText('the virtual file system driver is not installed');
  await expect(question).toContainText('Nothing has been changed yet.');
  await expect(question).toContainText('Linked files cannot catch writes');
  await expect(question.getByRole('button', { name: 'Run once from linked files' })).toBeVisible();
  await expect(question.getByRole('button', { name: 'Always run from linked files' })).toBeVisible();
});

test('deleting an instance asks first, and cancelling keeps it', async ({ page }) => {
  await boot(page, { games_instance_list: { instances: [grounded] } });

  await page.getByRole('button', { name: 'Delete Grounded' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog).toContainText('Delete Grounded?');
  await expect(dialog).toContainText('The game install and the pinned base are kept.');
  await dialog.getByRole('button', { name: 'Cancel' }).click();

  await expect(page.getByRole('dialog')).toHaveCount(0);
  await expect(page.getByTestId('instance-card')).toHaveCount(1);
});

test('creating an instance needs a name, explains how it runs, and opens the new instance', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [] },
    games_instance_create: {
      instanceId: 'grounded-1',
      name: 'Grounded',
      base: 'pinned',
      reusedBase: true,
      baseId: 'skyrim-se_steam_1.6.1170',
      unpinnedReason: null,
    },
    games_instance_get: groundedDetail,
    games_instance_check: cleanCheck,
  });

  await page.getByRole('button', { name: 'Create the first instance' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'New instance of Skyrim Special Edition' })).toBeVisible();
  await expect(dialog.getByLabel('How it will run')).toHaveValue('auto');
  await expect(dialog.getByLabel('How it will run')).toContainText('Virtual file system');
  await expect(dialog.getByLabel('How it will run')).toContainText('Automatic (recommended)');
  await expect(dialog.getByRole('radio', { name: /Linked base/ })).toContainText('Recommended');
  await expect(dialog.getByText('Type a name to enable Create.')).toBeVisible();
  await expect(dialog.getByRole('button', { name: 'Create', exact: true })).toBeDisabled();

  // A name of only spaces is still no name.
  await dialog.getByLabel('Name').fill('   ');
  await expect(dialog.getByRole('button', { name: 'Create', exact: true })).toBeDisabled();

  await dialog.getByLabel('Name').fill('Grounded');
  await expect(dialog.getByRole('button', { name: 'Create', exact: true })).toBeEnabled();
  await dialog.getByRole('button', { name: 'Create', exact: true }).click();

  await expect(page.getByTestId('instance-hero').getByRole('heading', { name: 'Grounded', exact: true })).toBeVisible();
});

test('a launch that starts names the process, how it runs, and what the page does about it', async ({ page }) => {
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_get: groundedDetail,
    games_instance_check: cleanCheck,
    games_instance_launch: {
      status: 'launched',
      pid: 4242,
      deployment: 'links',
      notice: 'The virtual file system is not set up, so this launch uses linked files.',
      findings: [],
      reason: null,
      next: null,
    },
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Edit Grounded' }).click();
  await page.getByRole('button', { name: 'Launch Grounded' }).click();

  const result = page.getByRole('status').filter({ hasText: 'The game is starting (process 4242)' });
  await expect(result).toContainText('Agora will put your files back when it closes.');
  await expect(result).toContainText('Running from linked files.');
  await expect(result).toContainText('The virtual file system is not set up, so this launch uses linked files.');
  await expect(page.getByRole('button', { name: 'Launch Grounded' })).toBeVisible();
});

test('the armed external-launcher launch shows the notice the backend sends, launcher prefix included', async ({ page }) => {
  // The backend's own words for a launcher hand-off (agora-core `LAUNCHER_NEXT_STEP` plus
  // `LAUNCHER_UNTESTED`): the page must show them, not a copy of its own.
  const notice =
    "Start the game from your launcher now. This instance is armed for two minutes and will use the launcher's "
    + "Wine or Proton prefix. The launcher's command prefix must be 'agora games wrap'. "
    + 'Launching through an external Wine or Proton launcher on Linux has not been tested on real hardware yet.';
  await boot(page, {
    games_instance_list: { instances: [grounded] },
    games_instance_get: groundedDetail,
    games_instance_check: cleanCheck,
    games_instance_steam_status: {
      supported: true,
      appId: '489830',
      expected: 'agora games wrap %command%',
      configured: null,
      wrapperPresent: true,
      files: [],
      problems: [],
    },
    games_instance_is_default: true,
    games_instance_launch: {
      status: 'launched',
      pid: null,
      deployment: null,
      notice,
      findings: [],
      reason: null,
      next: null,
    },
  });

  await cardFor(page, 'Grounded').getByRole('button', { name: 'Edit Grounded' }).click();
  const panel = page.getByTestId('steam-launch-panel');
  // The other-launcher route is folded away: it is not what a Steam player needs first.
  await expect(panel.getByRole('button', { name: 'Launch with another launcher' })).toBeHidden();
  await panel.getByText('Using Lutris, Heroic or Bottles?').click();
  await panel.getByRole('button', { name: 'Launch with another launcher' }).click();

  const handOff = page.getByTestId('instance-hero').getByRole('status').filter({ hasText: 'armed for two minutes' });
  await expect(handOff).toContainText("will use the launcher's Wine or Proton prefix");
  await expect(handOff).toContainText("The launcher's command prefix must be 'agora games wrap'.");
  await expect(handOff).toContainText('has not been tested on real hardware yet');
});
