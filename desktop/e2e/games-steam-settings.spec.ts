import { expect, test } from '@playwright/test';
import { expectNoUnmockedCommands, installGamesMock, OTHER_SLICES_REPLIES, SETTINGS_PAGE_REPLIES } from './support/games-mock';

test('Steam settings show found roots and let the player connect and disconnect a second one', async ({ page }) => {
  const path = '/home/player/custom Steam';
  const found = { path: '/home/player/.local/share/Steam', source: 'found', valid: true };
  await installGamesMock(page, {
    replies: {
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
      games_list: { games: [] },
      games_support_list: [
        { gameId: 'minecraft', name: 'Minecraft: Java Edition', source: { kind: 'builtIn' }, enabled: true, canDisable: false },
      ],
      list_official_plugins: { plugins: [], unavailableReason: null },
      games_steam_status: [found],
      pick_directory: path,
      games_steam_connect: [found, { path, source: 'connected', valid: true }],
      games_steam_disconnect: [found],
    },
    settings: { active_game: 'minecraft' },
  });
  await page.goto('/');
  await page.getByRole('navigation', { name: 'Main navigation' }).getByRole('button', { name: 'Settings', exact: true }).click();
  await page.getByRole('tablist', { name: / pages$/ }).getByRole('tab', { name: 'Game support' }).click();

  const steam = page.getByRole('region', { name: 'Steam' });
  await expect(steam.getByText(`Steam: found at ${found.path}`)).toBeVisible();
  await steam.getByRole('button', { name: 'Connect Steam…' }).click();
  await expect(steam.getByText(`Steam: found at ${path}`)).toBeVisible();
  await steam.getByRole('button', { name: /Disconnect/ }).click();
  await expect(steam.getByText(`Steam: found at ${path}`)).toHaveCount(0);
  await expect(steam.getByText(`Steam: found at ${found.path}`)).toBeVisible();
  await expectNoUnmockedCommands(page);
});
