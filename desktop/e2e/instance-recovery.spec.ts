import { test, expect, type Page } from '@playwright/test';

/**
 * The instance page's way out of an interrupted change (MASTER_SPEC §32.11): the banner shows
 * while the instance holds one, and keeping files aside asks first, then reports where they went.
 */

const INSTANCE_DETAIL: Record<string, unknown> = {
  row: {
    instance_id: 'test-instance',
    name: 'Test Instance',
    minecraft_version: '26.2',
    loader: 'fabric',
    loader_version: '0.16.9',
    is_modpack: false,
    is_locked: false,
    last_launched_at: '2026-07-12T10:00:00Z',
    jvm_memory_mb: 4096,
    jvm_gc: 'G1GC',
    jvm_custom_args: '',
    created_at: '2026-06-01T00:00:00Z',
  },
  manifest: {
    instance_id: 'test-instance',
    name: 'Test Instance',
    created_from_pack: null,
    minecraft_version: '26.2',
    loader: 'fabric',
    loader_version: '0.16.9',
    is_locked: false,
    mods: [],
    resourcepacks: [],
    shaders: [],
    datapacks: [],
    worlds: [],
    user_preferences: {},
  },
  pack_gaps: [],
};

async function installMock(page: Page, stuck: boolean) {
  await page.addInitScript(
    (params: { detail: Record<string, unknown>; stuck: boolean }) => {
      const { detail } = params;
      let stuck = params.stuck;
      const callbacks = new Map<number, (...args: unknown[]) => void>();
      let callbackId = 0;
      const commandArgs: Record<string, Record<string, unknown>[]> = {};
      const internals = {
        transformCallback(callback: (...args: unknown[]) => void) {
          const id = ++callbackId;
          callbacks.set(id, callback);
          return id;
        },
        unregisterCallback(id: number) { callbacks.delete(id); },
        invoke(command: string, args: Record<string, unknown> = {}) {
          (commandArgs[command] ??= []).push(args);
          if (command === 'get_setting') {
            const key = args.key as string;
            if (key === 'onboarding_complete') return Promise.resolve(true);
            if (key === 'launch_mode') return Promise.resolve('delegation');
            return Promise.resolve(null);
          }
          if (command.startsWith('plugin:event|')) return Promise.resolve(1);
          if (command === 'get_instance_detail') return Promise.resolve(detail);
          if (command === 'instance_recovery_status') {
            return Promise.resolve(stuck
              ? [{ kind: 'staged-apply', path: 'C:/Agora/instances/test-instance/.agora_stage' }]
              : []);
          }
          if (command === 'instance_recovery_resolve') {
            if (!args.keepAside) {
              return Promise.resolve({
                settled: [],
                unresolved: [{
                  kind: 'staged-apply',
                  reason: 'C:/Agora/instances/test-instance/.agora_stage/0b9e… holds files but no journal, so Agora cannot tell what they were for. Nothing was changed.',
                }],
                keptAt: [],
                busy: null,
              });
            }
            stuck = false;
            return Promise.resolve({
              settled: [],
              unresolved: [],
              keptAt: ['C:/Agora/instances/test-instance/.agora/moved-aside/stage-20261128T212600Z'],
              busy: null,
            });
          }
          if (command === 'list_instances') return Promise.resolve([]);
          if (command === 'list_categories') return Promise.resolve([]);
          if (command === 'list_snapshots') return Promise.resolve([]);
          if (command === 'list_instance_content') return Promise.resolve([]);
          if (command === 'for_you_items') return Promise.resolve([]);
          return Promise.resolve(null);
        },
      };
      Object.assign(window as unknown as Record<string, unknown>, {
        __TAURI_INTERNALS__: internals,
        __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
        __commandArgs: commandArgs,
      });
    },
    { detail: INSTANCE_DETAIL, stuck },
  );
  await page.addInitScript(() => {
    window.history.replaceState({ __agora: { type: 'instance-detail', instanceId: 'test-instance' } }, '');
  });
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Test Instance' })).toBeVisible();
}

test('an ordinary instance shows no recovery banner', async ({ page }) => {
  await installMock(page, false);
  await expect(page.getByTestId('instance-recovery-banner')).toHaveCount(0);
});

test('a stuck change is explained, and kept aside only after the player confirms', async ({ page }) => {
  await installMock(page, true);
  const banner = page.getByTestId('instance-recovery-banner');
  await expect(banner).toBeVisible();
  await expect(banner).toContainText('changes to it are paused');

  await banner.getByRole('button', { name: 'Try again' }).click();
  await banner.getByText('Why Agora couldn’t decide').click();
  await expect(banner).toContainText('holds files but no journal');
  await banner.screenshot({ path: 'test-results/instance-recovery-banner.png' });

  await banner.getByRole('button', { name: 'Keep files aside…' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog).toContainText('Nothing is deleted');
  await dialog.screenshot({ path: 'test-results/instance-recovery-confirm.png' });
  await dialog.getByRole('button', { name: 'Keep aside and continue' }).click();

  await expect(page.getByText('Files kept aside')).toBeVisible();
  await expect(page.getByTestId('instance-recovery-banner')).toHaveCount(0);
  const resolves = await page.evaluate(
    () => (window as unknown as { __commandArgs: Record<string, { keepAside: boolean }[]> })
      .__commandArgs.instance_recovery_resolve.map((args) => args.keepAside),
  );
  expect(resolves).toEqual([false, true]);
  await page.screenshot({ path: 'test-results/instance-recovery-after.png' });
});
