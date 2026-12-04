import { test, expect, type Page } from '@playwright/test';

// The Packs sub-tab and the pack review (MASTER_SPEC §34.7). The backend is mocked; what is
// asserted is what the page sends and shows.

const INSTANCE_DETAIL: Record<string, unknown> = {
  row: {
    instance_id: 'test-instance',
    name: 'Test Instance',
    minecraft_version: '1.21.1',
    loader: 'fabric',
    loader_version: '0.16.9',
    is_modpack: true,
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
    minecraft_version: '1.21.1',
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

const PINS = { minecraft: '1.21.1', loader: 'fabric', loader_version: '0.16.9' };

const MEMBERS = {
  instance: 'test-instance',
  legacy: false,
  members: [
    {
      member_id: 'kit-1',
      role: 'merged',
      kit: true,
      source: { provider: 'modrinth', project: 'better-combat-kit', display_name: 'Better Combat Kit' },
      revision: { version_id: 'v2', version_number: '2.0.0', archive_sha256: null },
      pins: PINS,
      adapted_to: null,
      installed_at: '2026-10-02T10:00:00Z',
      baseline: [{ path: 'mods/combat.jar', sha256: 'c'.repeat(64), size: 10 }],
    },
    {
      member_id: 'base-1',
      role: 'base',
      kit: false,
      source: { provider: 'modrinth', project: 'fabulously-optimized', display_name: 'Fabulously Optimized' },
      revision: { version_id: 'v1', version_number: '6.1.0', archive_sha256: null },
      pins: PINS,
      adapted_to: null,
      installed_at: '2026-10-01T10:00:00Z',
      baseline: [
        { path: 'mods/sodium.jar', sha256: 'a'.repeat(64), size: 10 },
        { path: 'config/sodium.json', sha256: 'b'.repeat(64), size: 10 },
      ],
    },
  ],
};

const SAME_MOD = {
  kind: 'sameMod',
  primaryId: 'iris',
  first: { project: 'iris' },
  second: { sha256: 'd'.repeat(64) },
};

function review(manyChanges: boolean, answered: boolean) {
  const mods = manyChanges
    ? Array.from({ length: 60 }, (_, index) => ({ path: `mods/mod-${String(index).padStart(2, '0')}.jar`, change: 'added' }))
    : [{ path: 'mods/sodium.jar', change: 'updated' }];
  return {
    plan: {
      applicable: answered,
      broken: false,
      alreadyInstalled: false,
      changes: [...mods, { path: 'config/sodium.json', change: 'updated' }],
      decisions: answered ? [] : [SAME_MOD],
      issues: [{ kind: 'cannotVerify', path: 'mods/sodium.jar', dependency: null }],
    },
    warnings: [],
  };
}

interface MockOptions {
  members?: unknown;
  manyChanges?: boolean;
  /** Reject the first apply as stale, as the core does when the instance changed. */
  staleFirstApply?: boolean;
  /** Refuse the first apply with an ordinary error (a locked instance, say). */
  failFirstApply?: boolean;
  /** Milliseconds before the snapshot setting is answered. */
  settingDelayMs?: number;
  /** Milliseconds before each plan is answered. */
  planDelayMs?: number;
  /** The plan also asks how to take a pack made for another version. */
  pinQuestion?: boolean;
}

async function installPacksMock(page: Page, options: MockOptions = {}) {
  await page.addInitScript(
    (params: {
      detail: unknown; members: unknown; reviews: { open: unknown; answered: unknown };
      staleFirstApply: boolean; failFirstApply: boolean; settingDelayMs: number; planDelayMs: number; pinQuestion: boolean;
    }) => {
      const later = <T,>(ms: number, value: T) => new Promise<T>((resolve) => setTimeout(() => resolve(value), ms));
      const pinDecision = (selected: string | null) => ({
        kind: 'packPinMismatch',
        members: [{ memberId: 'kit-1', name: 'Better Combat Kit', pins: { minecraft: '1.21.4', loader: 'fabric', loader_version: '0.16.9' } }],
        instance: { minecraft: '1.21.1', loader: 'fabric', loader_version: '0.16.9' },
        options: ['migrate', 'adapt'],
        migrateUnavailable: null,
        selected,
      });
      const withPin = (review: unknown, selected: string | null) => {
        if (!params.pinQuestion) return review;
        const copy = JSON.parse(JSON.stringify(review));
        copy.plan.decisions.push(pinDecision(selected));
        copy.plan.applicable = copy.plan.applicable && selected !== null;
        return copy;
      };
      const callbacks = new Map<number, (...args: unknown[]) => void>();
      let callbackId = 0;
      const calls: { command: string; args: Record<string, unknown> }[] = [];
      let nextReview = 1;
      let applies = 0;
      const revisions = new Map<string, number>();
      const internals = {
        transformCallback(callback: (...args: unknown[]) => void) {
          const id = ++callbackId;
          callbacks.set(id, callback);
          return id;
        },
        unregisterCallback(id: number) { callbacks.delete(id); },
        invoke(command: string, args: Record<string, unknown> = {}) {
          calls.push({ command, args });
          if (command === 'get_setting') {
            const key = args.key as string;
            if (key === 'onboarding_complete') return Promise.resolve(true);
            if (key === 'launch_mode') return Promise.resolve('delegation');
            if (key === 'snapshot_before_pack_changes') return later(params.settingDelayMs, true);
            return Promise.resolve(null);
          }
          if (command === 'get_registry_status') {
            return Promise.resolve({
              has_cached_db: true, cached_tag: 'test', cached_schema_version: 5, latest_tag: 'test',
              update_available: false, checked: true, message: 'Catalog ready.',
            });
          }
          if (command.startsWith('plugin:event|')) return Promise.resolve(1);
          if (command === 'get_instance_detail') return Promise.resolve(params.detail);
          if (command === 'pack_list') return Promise.resolve(params.members);
          if (command === 'pick_open_file') return Promise.resolve('C:/packs/new.mrpack');
          if (command === 'pack_plan') {
            const reviewId = `review-${nextReview++}`;
            revisions.set(reviewId, 0);
            return later(params.planDelayMs, { reviewId, revision: 0, ...(withPin(params.reviews.open, null) as object) });
          }
          if (command === 'pack_replan') {
            const reviewId = String(args.reviewId);
            const revision = (revisions.get(reviewId) ?? 0) + 1;
            revisions.set(reviewId, revision);
            const choices = args.choices as { sameMod?: unknown[]; pinMismatch?: string };
            const answered = (choices.sameMod ?? []).length > 0;
            const base = answered ? params.reviews.answered : params.reviews.open;
            return Promise.resolve({ reviewId, revision, ...(withPin(base, choices.pinMismatch ?? null) as object) });
          }
          if (command === 'pack_apply') {
            applies += 1;
            if (params.failFirstApply && applies === 1) {
              return Promise.reject({ code: 'ERR_INSTANCE_LOCKED', message: 'The instance is locked.' });
            }
            if (params.staleFirstApply && applies === 1) {
              return Promise.reject({ code: 'ERR_PACK_REVIEW_STALE', message: 'This pack review was already applied or its instance or archive changed.' });
            }
            return Promise.resolve({ snapshotId: args.snapshot === false ? null : 'snap-1', keptAside: [], cleanupPending: false });
          }
          if (command === 'pack_discard') return Promise.resolve(null);
          if (command === 'list_instances') return Promise.resolve([]);
          if (command === 'list_categories') return Promise.resolve([]);
          if (command === 'list_manifest_loaders') return Promise.resolve([]);
          if (command === 'list_manifest_mc_versions') return Promise.resolve([]);
          if (command === 'for_you_items') return Promise.resolve([]);
          return Promise.resolve(null);
        },
      };
      Object.assign(window as unknown as Record<string, unknown>, {
        __TAURI_INTERNALS__: internals,
        __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
        __calls: calls,
      });
      window.history.replaceState({ __agora: { type: 'instance-detail', instanceId: 'test-instance' } }, '');
    },
    {
      detail: INSTANCE_DETAIL,
      members: options.members ?? MEMBERS,
      reviews: { open: review(!!options.manyChanges, false), answered: review(!!options.manyChanges, true) },
      staleFirstApply: !!options.staleFirstApply,
      failFirstApply: !!options.failFirstApply,
      settingDelayMs: options.settingDelayMs ?? 0,
      planDelayMs: options.planDelayMs ?? 0,
      pinQuestion: !!options.pinQuestion,
    },
  );
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Test Instance' })).toBeVisible();
}

async function callsOf(page: Page, command: string) {
  return page.evaluate(
    (name) => (window as unknown as { __calls: { command: string; args: Record<string, unknown> }[] }).__calls
      .filter((call) => call.command === name)
      .map((call) => call.args),
    command,
  );
}

async function openPacks(page: Page) {
  await page.getByRole('button', { name: 'Content', exact: true }).click();
  await page.getByRole('button', { name: 'Packs', exact: true }).click();
  await expect(page.getByTestId('packs-panel')).toBeVisible();
}

test.describe('Packs sub-tab', () => {
  test('Content opens on Mods, and Packs lists the base first with its chips', async ({ page }) => {
    await installPacksMock(page);
    await expect(page.getByRole('button', { name: /^Mods \(/ })).toHaveAttribute('aria-current', 'page');
    await openPacks(page);
    const cards = page.locator('[data-testid^="pack-member-"]');
    await expect(cards).toHaveCount(2);
    await expect(cards.nth(0)).toContainText('Fabulously Optimized');
    await expect(cards.nth(0)).toContainText('Base');
    await expect(cards.nth(0)).toContainText('Made for Minecraft 1.21.1 · Fabric 0.16.9');
    await expect(cards.nth(0).getByRole('button', { name: 'Remove' })).toHaveCount(0);
    await expect(cards.nth(1)).toContainText('Kit');
    await expect(cards.nth(1).getByRole('button', { name: 'Remove' })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Update all' })).toBeVisible();
  });

  test('an empty instance offers a pack file and Kits in Browse', async ({ page }) => {
    await installPacksMock(page, { members: { instance: 'test-instance', legacy: false, members: [] } });
    await openPacks(page);
    const empty = page.getByTestId('packs-empty');
    await expect(empty).toContainText('No packs in this instance yet');
    await expect(empty.getByRole('button', { name: 'Add a pack file…' })).toBeVisible();
    await expect(empty.getByRole('button', { name: 'Find Kits in Browse' })).toBeVisible();
  });

  test('a question blocks Apply until answered, and Apply sends the shown revision and the snapshot box', async ({ page }) => {
    await installPacksMock(page);
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByTestId('pack-review-summary')).toHaveText('Updates 1 · 1 other file · 1 question');
    const apply = dialog.getByTestId('pack-review-apply');
    await expect(apply).toBeDisabled();
    await expect(apply).toHaveText('Answer the question first');
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'updateMembers', members: ['kit-1'] } },
    });

    await dialog.getByRole('radio', { name: 'Different mods' }).click();
    await expect(apply).toBeEnabled();
    await expect(apply).toHaveText('Apply 2 changes');
    const replan = (await callsOf(page, 'pack_replan'))[0];
    expect(replan.choices).toEqual({ sameMod: [{ first: { project: 'iris' }, second: { sha256: 'd'.repeat(64) }, same: false }] });
    await expect(dialog.getByTestId('pack-review-notes')).toContainText('Agora cannot read what sodium.jar needs.');

    // The planner drops an answered look-alike question; the review still shows it, answered.
    await expect(dialog.getByRole('radio', { name: 'Different mods' })).toHaveAttribute('aria-checked', 'true');
    await dialog.getByRole('checkbox', { name: 'Take a snapshot first' }).uncheck();
    await apply.click();
    await expect(dialog).toBeHidden();
    // Dev mode's StrictMode opens and discards one review first, so the id is the answered one's.
    const answeredId = (await callsOf(page, 'pack_replan'))[0].reviewId;
    expect((await callsOf(page, 'pack_apply'))[0]).toEqual({
      reviewId: answeredId, revision: 1, instanceId: 'test-instance', snapshot: false,
    });
    await expect(page.getByRole('status')).toHaveText('Done.');
  });

  test('the summary and Apply stay in view while a long review scrolls', async ({ page }) => {
    await page.setViewportSize({ width: 1100, height: 700 });
    await installPacksMock(page, { manyChanges: true });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('button', { name: 'Show all 60 changes' }).click();
    const body = dialog.getByTestId('pack-review-body');
    const scrollable = await body.evaluate((node) => node.scrollHeight > node.clientHeight);
    expect(scrollable).toBe(true);
    await body.evaluate((node) => { node.scrollTop = node.scrollHeight; });
    await expect(dialog.getByTestId('pack-review-summary')).toBeInViewport();
    await expect(dialog.getByTestId('pack-review-apply')).toBeInViewport();
  });

  test('a stale apply plans again and says why', async ({ page }) => {
    await installPacksMock(page, { staleFirstApply: true });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('radio', { name: 'Same mod' }).click();
    const plansBefore = (await callsOf(page, 'pack_plan')).length;
    await dialog.getByTestId('pack-review-apply').click();
    await expect(dialog).toContainText('Files changed since you opened this. Here is the new plan.');
    // The new plan asks its question again; nothing was applied.
    await expect(dialog.getByTestId('pack-review-apply')).toHaveText('Answer the question first');
    expect(await callsOf(page, 'pack_plan')).toHaveLength(plansBefore + 1);
  });

  test('a failed apply leaves nothing to apply and offers a fresh review', async ({ page }) => {
    await installPacksMock(page, { failFirstApply: true });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('radio', { name: 'Same mod' }).click();
    await dialog.getByTestId('pack-review-apply').click();
    await expect(dialog).toContainText('The instance is locked.');
    await expect(dialog.getByTestId('pack-review-apply')).toBeDisabled();
    await dialog.getByRole('button', { name: 'Review again' }).click();
    await expect(dialog.getByTestId('pack-review-apply')).toHaveText('Answer the question first');
  });

  test('a late setting read never undoes the player unticking the snapshot box', async ({ page }) => {
    await installPacksMock(page, { settingDelayMs: 1500 });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update' }).click();
    const dialog = page.getByRole('dialog');
    const box = dialog.getByRole('checkbox', { name: 'Take a snapshot first' });
    await box.uncheck();
    await page.waitForTimeout(2000);
    await expect(box).not.toBeChecked();
  });

  test('closing while the plan is still coming discards it when it arrives', async ({ page }) => {
    await installPacksMock(page, { planDelayMs: 1500 });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toBeHidden();
    await expect.poll(async () => (await callsOf(page, 'pack_discard')).length, { timeout: 5000 })
      .toBe((await callsOf(page, 'pack_plan')).length);
  });

  test('an answered move-or-adapt question stays on screen and can change', async ({ page }) => {
    await installPacksMock(page, { pinQuestion: true });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('radio', { name: /Move this instance to Minecraft 1\.21\.4/ }).click();
    const adapt = dialog.getByRole('radio', { name: /Adapt the pack to Minecraft 1\.21\.1/ });
    await expect(adapt).toBeVisible();
    await adapt.click();
    await expect(adapt).toHaveAttribute('aria-checked', 'true');
    const replans = await callsOf(page, 'pack_replan');
    expect(replans[replans.length - 1].choices).toMatchObject({ pinMismatch: 'adapt' });
  });
});
