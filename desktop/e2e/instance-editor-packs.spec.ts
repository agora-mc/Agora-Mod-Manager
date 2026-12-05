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

/** A review whose only problem is a declared break: `declaredIncompatibility` blocks
 *  (the plan needs Apply anyway), `unverifiableIncompatibility` only warns. */
function withBreak(
  open: ReturnType<typeof review>,
  kind: 'declaredIncompatibility' | 'unverifiableIncompatibility',
  selected: boolean,
) {
  const blocking = kind === 'declaredIncompatibility';
  return {
    ...open,
    plan: {
      ...open.plan,
      applicable: blocking ? selected : true,
      broken: blocking,
      issues: [{ kind, path: 'mods/sodium.jar', incompatible: 'iris' }],
      decisions: blocking ? [{ kind: 'applyAnyway', selected }] : [],
    },
  };
}

interface MockOptions {
  members?: unknown;
  manyChanges?: boolean;
  /** The members `pack_list` reports once a change has been applied (a pack removed, say). */
  membersAfterApply?: unknown;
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
  /** The plan's only problem is this declared break. */
  breakIssue?: 'declaredIncompatibility' | 'unverifiableIncompatibility';
  /** The rows the Mods list shows. */
  content?: unknown[];
  /** The catalog's packs, as Browse lists them. */
  catalog?: unknown[];
  /** Every instance, as the Instances page lists them. */
  instances?: unknown[];
  /** Refuse every plan that has not been given this override, as the core does. */
  refuse?: 'unverified' | 'running' | 'changed' | 'hostUndeclared';
  /** A catalog pack's locked releases, newest first. */
  versions?: unknown[];
}

async function installPacksMock(page: Page, options: MockOptions = {}) {
  await page.addInitScript(
    (params: {
      detail: unknown; members: unknown; membersAfterApply: unknown; reviews: { open: unknown; answered: unknown };
      staleFirstApply: boolean; failFirstApply: boolean; settingDelayMs: number; planDelayMs: number; pinQuestion: boolean;
      content: unknown[]; catalog: unknown[]; instances: unknown[];
      refuse: string | null; versions: unknown[];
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
      // What `pack_list` reads. A test can swap it for the list after a change, or with
      // `__setPackMembers`, to stand in for something else changing the instance.
      const state = { members: params.members, applied: false };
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
          if (command === 'pack_list') {
            return Promise.resolve(state.applied && params.membersAfterApply ? params.membersAfterApply : state.members);
          }
          if (command === 'pick_open_file') return Promise.resolve('C:/packs/new.mrpack');
          if (command === 'pack_plan') {
            const request = args.request as {
              operation: { kind: string; allowUnverified?: boolean; acceptChanged?: boolean };
              allowWhileRunning?: boolean;
            };
            if (params.refuse === 'changed' && request.operation.kind === 'addCatalog' && !request.operation.acceptChanged) {
              return Promise.reject({
                code: 'ERR_PROVIDER_PACK_CHANGED',
                message: 'The source now serves something different for version v1 than the curators reviewed.',
              });
            }
            if (params.refuse === 'hostUndeclared' && !request.operation.allowUnverified) {
              return Promise.reject({
                code: 'ERR_PROVIDER_ARCHIVE_HOST_UNDECLARED',
                message: 'The archive from Better Combat Kit (kit-1) is on files.example, outside the provider\'s declared HTTPS download hosts.',
              });
            }
            if (params.refuse === 'unverified' && !request.operation.allowUnverified) {
              return Promise.reject({
                code: 'ERR_LOW_SECURITY_DISABLED',
                message: 'This provider publishes no hash for 2 files.',
              });
            }
            if (params.refuse === 'running' && !request.allowWhileRunning) {
              return Promise.reject({
                code: 'ERR_INSTANCE_RUNNING',
                message: "The game is running in 'test-instance'; close it before changing this instance.",
              });
            }
            const reviewId = `review-${nextReview++}`;
            revisions.set(reviewId, 0);
            return later(params.planDelayMs, { reviewId, revision: 0, ...(withPin(params.reviews.open, null) as object) });
          }
          if (command === 'pack_replan') {
            const reviewId = String(args.reviewId);
            const revision = (revisions.get(reviewId) ?? 0) + 1;
            revisions.set(reviewId, revision);
            const choices = args.choices as { sameMod?: unknown[]; pinMismatch?: string; applyAnyway?: boolean };
            const answered = (choices.sameMod ?? []).length > 0 || choices.applyAnyway === true;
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
            state.applied = true;
            return Promise.resolve({ snapshotId: args.snapshot === false ? null : 'snap-1', keptAside: [], cleanupPending: false });
          }
          if (command === 'pack_discard') return Promise.resolve(null);
          if (command === 'browse_items') return Promise.resolve(params.catalog);
          if (command === 'list_instance_content') return Promise.resolve(params.content);
          if (command === 'enrich_instance_content') return Promise.resolve([]);
          if (command === 'get_cached_instance_updates') return Promise.resolve([]);
          if (command === 'check_instance_updates') return Promise.resolve([]);
          if (command === 'list_instances') return Promise.resolve(params.instances);
          if (command === 'list_pack_versions') return Promise.resolve(params.versions);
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
        /** Stand in for another screen changing the instance's packs. */
        __setPackMembers: (next: unknown) => { state.members = next; },
      });
      window.history.replaceState({ __agora: { type: 'instance-detail', instanceId: 'test-instance' } }, '');
    },
    {
      detail: INSTANCE_DETAIL,
      members: options.members ?? MEMBERS,
      membersAfterApply: options.membersAfterApply ?? null,
      reviews: options.breakIssue
        ? {
            open: withBreak(review(!!options.manyChanges, false), options.breakIssue, false),
            answered: withBreak(review(!!options.manyChanges, false), options.breakIssue, true),
          }
        : { open: review(!!options.manyChanges, false), answered: review(!!options.manyChanges, true) },
      staleFirstApply: !!options.staleFirstApply,
      failFirstApply: !!options.failFirstApply,
      settingDelayMs: options.settingDelayMs ?? 0,
      planDelayMs: options.planDelayMs ?? 0,
      pinQuestion: !!options.pinQuestion,
      content: options.content ?? [],
      catalog: options.catalog ?? [],
      instances: options.instances ?? [],
      refuse: options.refuse ?? null,
      versions: options.versions ?? [],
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

  test('an empty instance offers a pack file and Browse', async ({ page }) => {
    await installPacksMock(page, { members: { instance: 'test-instance', legacy: false, members: [] } });
    await openPacks(page);
    const empty = page.getByTestId('packs-empty');
    await expect(empty).toContainText('No packs in this instance yet');
    await expect(empty.getByRole('button', { name: 'Add a pack…' })).toBeVisible();
    await expect(empty.getByRole('button', { name: 'Browse packs' })).toBeVisible();
  });

  test('a question blocks Apply until answered, and Apply sends the shown revision and the snapshot box', async ({ page }) => {
    await installPacksMock(page);
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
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
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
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
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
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
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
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
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    const box = dialog.getByRole('checkbox', { name: 'Take a snapshot first' });
    await box.uncheck();
    await page.waitForTimeout(2000);
    await expect(box).not.toBeChecked();
  });

  test('closing while the plan is still coming discards it when it arrives', async ({ page }) => {
    await installPacksMock(page, { planDelayMs: 1500 });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toBeHidden();
    await expect.poll(async () => (await callsOf(page, 'pack_discard')).length, { timeout: 5000 })
      .toBe((await callsOf(page, 'pack_plan')).length);
  });

  test('an answered move-or-adapt question stays on screen and can change', async ({ page }) => {
    await installPacksMock(page, { pinQuestion: true });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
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

// ── Other ways to update, and the two refusals a player can override ─────────

/** A Kit added from Agora's catalog, so it has locked releases to choose from. */
const CATALOG_MEMBERS = {
  instance: 'test-instance',
  legacy: false,
  members: [{
    member_id: 'kit-cat',
    role: 'merged',
    kit: true,
    source: { provider: 'agora-catalog', project: 'cozy-kit', display_name: 'Cozy Kit' },
    revision: { version_id: '1.0.0', version_number: '1.0.0', archive_sha256: null },
    pins: PINS,
    adapted_to: null,
    installed_at: '2026-10-02T10:00:00Z',
    baseline: [{ path: 'mods/cozy.jar', sha256: 'e'.repeat(64), size: 10 }],
  }],
};

const COZY_RELEASES = [
  { pack_id: 'cozy-kit', version: '1.2.0', minecraft_version: '1.21.1', loader: 'fabric', loader_version: '0.16.9', changelog: null },
  { pack_id: 'cozy-kit', version: '1.0.0', minecraft_version: '1.21.1', loader: 'fabric', loader_version: '0.16.9', changelog: null },
];

test.describe('more ways to update', () => {
  test('a pack from a content source can also update from a file', async ({ page }) => {
    await installPacksMock(page);
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'More for Better Combat Kit' }).click();
    await page.getByRole('menuitem', { name: 'Update from a file…' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByTestId('pack-review-summary')).toHaveText('Updates 1 · 1 other file · 1 question');
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'updateFromFile', memberId: 'kit-1', archive: 'C:/packs/new.mrpack' } },
    });
  });

  test('a catalog pack updates to the release the player picks', async ({ page }) => {
    await installPacksMock(page, { members: CATALOG_MEMBERS, versions: COZY_RELEASES });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-cat').getByRole('button', { name: 'More for Cozy Kit' }).click();
    await page.getByRole('menuitem', { name: 'Choose a release…' }).click();
    const picker = page.getByRole('dialog', { name: 'Choose a release of Cozy Kit' });
    await expect(picker.getByTestId('pack-release-1.0.0')).toContainText('Installed');
    await picker.getByTestId('pack-release-1.2.0').click();
    const review = page.getByRole('dialog', { name: 'Update Cozy Kit to 1.2.0' });
    await expect(review.getByTestId('pack-review-summary')).toHaveText('Updates 1 · 1 other file · 1 question');
    expect(await callsOf(page, 'list_pack_versions')).toContainEqual({ packId: 'cozy-kit' });
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'updateMembers', members: ['kit-cat'], release: '1.2.0' } },
    });
  });

  test('a pack from a content source offers no release list', async ({ page }) => {
    await installPacksMock(page);
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'More for Better Combat Kit' }).click();
    await expect(page.getByRole('menuitem', { name: 'Update from a file…' })).toBeVisible();
    await expect(page.getByRole('menuitem', { name: 'Choose a release…' })).toHaveCount(0);
  });

  test('files with no published hash are refused until the player takes them anyway', async ({ page }) => {
    await installPacksMock(page, { refuse: 'unverified' });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText('This provider publishes no hash for 2 files.');
    await expect(dialog).toContainText('cannot check');
    await expect(dialog.getByTestId('pack-review-apply')).toBeDisabled();
    await dialog.getByRole('button', { name: 'Use them without a check' }).click();
    await expect(dialog.getByTestId('pack-review-summary')).toHaveText('Updates 1 · 1 other file · 1 question');
    const plans = await callsOf(page, 'pack_plan');
    expect(plans[plans.length - 1]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'updateMembers', members: ['kit-1'], allowUnverified: true } },
    });
    // The override sticks for this dialog: reviewing again does not ask a second time.
    await expect(dialog.getByRole('button', { name: 'Use them without a check' })).toHaveCount(0);
  });

  test('a pack archive from a host its source did not declare is refused until the player takes it anyway', async ({ page }) => {
    await installPacksMock(page, { refuse: 'hostUndeclared' });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    // The backend's message names the host; the page adds what it means.
    await expect(dialog).toContainText('outside the provider');
    await expect(dialog).toContainText(
      "This pack's download comes from a site its source didn't list. Continue only if you trust it.",
    );
    await expect(dialog.getByTestId('pack-review-apply')).toBeDisabled();
    // No hash is missing here: that refusal keeps its own words.
    await expect(dialog.getByRole('button', { name: 'Use them without a check' })).toHaveCount(0);

    await dialog.getByRole('button', { name: 'Use it anyway' }).click();
    await expect(dialog.getByTestId('pack-review-summary')).toHaveText('Updates 1 · 1 other file · 1 question');
    const plans = await callsOf(page, 'pack_plan');
    expect(plans[plans.length - 1]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'updateMembers', members: ['kit-1'], allowUnverified: true } },
    });
    await expect(dialog.getByRole('button', { name: 'Use it anyway' })).toHaveCount(0);
  });

  test('a running game is refused until the player chooses to change it anyway', async ({ page }) => {
    await installPacksMock(page, { refuse: 'running' });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Remove' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText('close it before changing this instance');
    await expect(dialog).toContainText('can crash');
    await dialog.getByRole('button', { name: 'Change it while the game runs' }).click();
    await expect(dialog.getByTestId('pack-review-summary')).toHaveText('Updates 1 · 1 other file · 1 question');
    const plans = await callsOf(page, 'pack_plan');
    expect(plans[plans.length - 1]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'remove', memberId: 'kit-1' }, allowWhileRunning: true },
    });
  });

  test('a removal is never offered the no-hash override, which it cannot use', async ({ page }) => {
    await installPacksMock(page, { refuse: 'running' });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Remove' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByRole('button', { name: 'Change it while the game runs' })).toBeVisible();
    await expect(dialog.getByRole('button', { name: 'Use them without a check' })).toHaveCount(0);
  });

  test('a break whose range holds is a problem the player must accept', async ({ page }) => {
    await installPacksMock(page, { breakIssue: 'declaredIncompatibility' });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    const problems = dialog.getByTestId('pack-review-problems');
    await expect(problems).toContainText('sodium.jar says it does not work with iris');
    await expect(dialog.getByTestId('pack-review-apply')).toBeDisabled();
    await problems.getByRole('checkbox', { name: /Apply anyway/ }).check();
    await expect(dialog.getByTestId('pack-review-apply')).toBeEnabled();
    const replans = await callsOf(page, 'pack_replan');
    expect(replans[replans.length - 1].choices).toMatchObject({ applyAnyway: true });
  });

  test('a break Agora cannot check is a warning that never stops the change', async ({ page }) => {
    await installPacksMock(page, { breakIssue: 'unverifiableIncompatibility' });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByTestId('pack-review-warnings')).toContainText(
      "sodium.jar says it breaks some versions of iris. Agora can't tell whether yours is one of them.",
    );
    await expect(dialog.getByTestId('pack-review-problems')).toHaveCount(0);
    await expect(dialog.getByTestId('pack-review-apply')).toBeEnabled();
  });

  test('a running game rules out moving the instance, and adapting still works', async ({ page }) => {
    await installPacksMock(page, { refuse: 'running', pinQuestion: true });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('button', { name: 'Change it while the game runs' }).click();

    // The core never migrates a running instance, so Move cannot be chosen.
    const move = dialog.getByRole('radio', { name: /Move this instance to Minecraft 1\.21\.4/ });
    await expect(move).toBeDisabled();
    await expect(move).toContainText('Close the game to move this instance; then review again.');
    const adapt = dialog.getByRole('radio', { name: /Adapt the pack to Minecraft 1\.21\.1/ });
    await expect(adapt).toBeEnabled();
    await adapt.click();
    await expect(adapt).toHaveAttribute('aria-checked', 'true');
    const replans = await callsOf(page, 'pack_replan');
    expect(replans[replans.length - 1].choices).toMatchObject({ pinMismatch: 'adapt' });
  });
});

// ── Adding a pack from the catalog ───────────────────────────────────────────

/** The catalog as Browse lists it: an ordinary pack first, a Kit after it, and a pack whose
 *  source the merge cannot take, which is not offered. */
const CATALOG_PACKS = [
  {
    id: 'fabulously-optimized',
    name: 'Fabulously Optimized',
    content_type: 'pack',
    download_strategy: 'modrinth_id',
    source_identifier: 'fabulously-optimized',
    description: 'A fast, familiar setup.',
    pack_role: null,
  },
  {
    id: 'better-combat-kit',
    name: 'Better Combat Kit',
    content_type: 'pack',
    download_strategy: 'curated_pack',
    source_identifier: 'better-combat-kit',
    description: 'Combat mods for an instance you already have.',
    pack_role: 'kit',
  },
  {
    id: 'manual-pack',
    name: 'Manual Pack',
    content_type: 'pack',
    download_strategy: 'manual_link',
    source_identifier: 'https://example.org/pack',
    description: 'Downloaded by hand.',
    pack_role: null,
  },
];

function modRow(filename: string, displayName: string, packManaged: boolean) {
  return {
    key: `mod:${filename}:abc`,
    filename,
    display_name: displayName,
    version: '1.0.0',
    content_type: 'mod',
    enabled: true,
    installed_at: '2026-10-01T10:00:00Z',
    source: 'modrinth',
    source_label: 'Modrinth',
    pack_managed: packManaged,
    installed_as_dependency: false,
    update_pinned: false,
    source_url: null,
    registry_id: null,
    modrinth_id: `p-${filename}`,
    mod_jar_id: null,
    loader_mod_id: null,
    size_bytes: 2048,
    file_present: true,
    file_state: 'ok',
    resolved_path: `C:/instances/test-instance/mods/${filename}`,
    author: 'Author',
    categories: ['Optimization'],
    icon_url: null,
    curation_status: 'curated',
    agora_score: null,
    modrinth_downloads: null,
    metadata_status: 'unavailable',
  };
}

const MOD_ROWS = [
  modRow('sodium.jar', 'Sodium', true),
  modRow('journeymap.jar', 'JourneyMap', false),
];

/** The Kit ships the base pack's mod too: the file is theirs together. */
const SHARED_MEMBERS = {
  instance: 'test-instance',
  legacy: false,
  members: [
    MEMBERS.members[1],
    { ...MEMBERS.members[0], baseline: [{ path: 'mods/sodium.jar', sha256: 'c'.repeat(64), size: 10 }] },
  ],
};

/** The instance with only its base pack left, as it reads after the Kit is detached. */
const BASE_ONLY_MEMBERS = {
  instance: 'test-instance',
  legacy: false,
  members: [MEMBERS.members[1]],
};

/** The mods list including the Kit's own mod, which stays behind when it is detached. */
const DETACH_ROWS = [
  modRow('sodium.jar', 'Sodium', true),
  modRow('combat.jar', 'Battle Combat', true),
  modRow('journeymap.jar', 'JourneyMap', false),
];

/** Two Kits with one title, each with its own mod. */
const SAME_TITLE_MEMBERS = {
  instance: 'test-instance',
  legacy: false,
  members: [
    {
      member_id: 'kit-a',
      role: 'merged',
      kit: true,
      source: { provider: 'modrinth', project: 'cozy-a', display_name: 'Cozy Kit' },
      revision: { version_id: 'v1', version_number: '1.0.0', archive_sha256: null },
      pins: PINS,
      adapted_to: null,
      installed_at: '2026-10-02T10:00:00Z',
      baseline: [{ path: 'mods/cozy-alpha.jar', sha256: 'a'.repeat(64), size: 10 }],
    },
    {
      member_id: 'kit-b',
      role: 'merged',
      kit: true,
      source: { provider: 'modrinth', project: 'cozy-b', display_name: 'Cozy Kit' },
      revision: { version_id: 'v2', version_number: '2.0.0', archive_sha256: null },
      pins: PINS,
      adapted_to: null,
      installed_at: '2026-10-03T10:00:00Z',
      baseline: [{ path: 'mods/cozy-beta.jar', sha256: 'b'.repeat(64), size: 10 }],
    },
  ],
};

const SAME_TITLE_ROWS = [
  modRow('cozy-alpha.jar', 'Cozy Alpha', true),
  modRow('cozy-beta.jar', 'Cozy Beta', true),
];

test.describe('Add a pack…', () => {
  test('offers the catalog with Kits first and adds the chosen one through the review', async ({ page }) => {
    await installPacksMock(page, { catalog: CATALOG_PACKS });
    await openPacks(page);
    await page.getByRole('button', { name: 'Add a pack…' }).click();

    const dialog = page.getByRole('dialog', { name: 'Add a pack' });
    await expect(dialog).toBeVisible();
    const rows = dialog.locator('[data-testid="add-pack-catalog"] li button');
    await expect(rows).toHaveCount(2);
    // The Kit comes first even though the catalog lists it second.
    await expect(rows.nth(0)).toContainText('Better Combat Kit');
    await expect(rows.nth(0)).toContainText('Kit');
    await expect(rows.nth(0)).toContainText('Combat mods for an instance you already have.');
    await expect(rows.nth(1)).toContainText('Fabulously Optimized');

    await rows.nth(0).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByRole('dialog')).toContainText('Add Better Combat Kit');
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'addCatalog', catalog: 'better-combat-kit' } },
    });
  });

  test('a Modrinth pack is added from its source, not as a catalog recipe', async ({ page }) => {
    await installPacksMock(page, { catalog: CATALOG_PACKS });
    await openPacks(page);
    await page.getByRole('button', { name: 'Add a pack…' }).click();
    const dialog = page.getByRole('dialog', { name: 'Add a pack' });
    await expect(dialog).not.toContainText('Manual Pack');
    await dialog.getByRole('button', { name: /Fabulously Optimized/ }).click();
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'addProvider', provider: 'modrinth', project: 'fabulously-optimized' } },
    });
  });

  test('a catalog pack its source changed is added only as uncurated content, when the player says so', async ({ page }) => {
    await installPacksMock(page, { catalog: CATALOG_PACKS, refuse: 'changed' });
    await openPacks(page);
    await page.getByRole('button', { name: 'Add a pack…' }).click();
    await page.getByRole('dialog', { name: 'Add a pack' }).getByRole('button', { name: /Better Combat Kit/ }).click();
    const review = page.getByRole('dialog');
    await expect(review).toContainText('than the curators reviewed');
    await expect(review).toContainText('no longer curated content');
    await expect(review.getByTestId('pack-review-apply')).toBeDisabled();
    await review.getByRole('button', { name: 'Add it as uncurated content' }).click();
    await expect(review.getByTestId('pack-review-summary')).toHaveText('Updates 1 · 1 other file · 1 question');
    const plans = await callsOf(page, 'pack_plan');
    expect(plans[plans.length - 1]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'addCatalog', catalog: 'better-combat-kit', acceptChanged: true } },
    });
  });

  test('From a file… still adds a pack file', async ({ page }) => {
    await installPacksMock(page, { catalog: CATALOG_PACKS });
    await openPacks(page);
    await page.getByRole('button', { name: 'Add a pack…' }).click();
    await page.getByRole('dialog', { name: 'Add a pack' }).getByRole('button', { name: 'From a file…' }).click();

    await expect(page.getByRole('dialog')).toContainText('Add a pack');
    expect((await callsOf(page, 'pick_open_file'))[0]).toBeTruthy();
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'test-instance',
      request: { operation: { kind: 'add', archive: 'C:/packs/new.mrpack' } },
    });
  });

  test('an empty catalog still offers a file', async ({ page }) => {
    await installPacksMock(page, { catalog: [] });
    await openPacks(page);
    await page.getByRole('button', { name: 'Add a pack…' }).click();
    const dialog = page.getByRole('dialog', { name: 'Add a pack' });
    await expect(dialog).toContainText('No packs in the catalog yet. You can still add a pack file.');
    await expect(dialog.getByRole('button', { name: 'From a file…' })).toBeVisible();
  });

  test('the More menu opens the same dialog on the Packs tab', async ({ page }) => {
    await installPacksMock(page, { catalog: CATALOG_PACKS });
    await page.getByRole('button', { name: 'More' }).click();
    await page.getByRole('menuitem', { name: 'Add a pack…' }).click();
    await expect(page.getByTestId('packs-panel')).toBeVisible();
    await expect(page.getByRole('dialog', { name: 'Add a pack' })).toBeVisible();
  });
});

// ── The mod list knows which pack owns a row ─────────────────────────────────

/** A mod's row in the scrolling table: the Actions table repeats it, so scope to the first. */
function modTableRow(page: Page, name: string) {
  return page.locator('table').first().getByRole('row', { name: new RegExp(name) });
}

test.describe('the mod list and packs', () => {
  test('shows a chip on a mod a pack installed and nothing on the player’s own', async ({ page }) => {
    await installPacksMock(page, { content: MOD_ROWS });
    const chips = page.getByTestId('pack-owner-chip');
    await expect(chips).toHaveCount(1);
    await expect(chips).toHaveText('Fabulously Optimized');
    await expect(chips).toHaveAttribute('title', 'Installed by Fabulously Optimized. Removing that pack removes this unless you keep it.');
    await expect(modTableRow(page, 'Sodium')).toContainText('Fabulously Optimized');
    await expect(modTableRow(page, 'JourneyMap')).not.toContainText('Fabulously Optimized');
  });

  test('the Pack filter narrows to one pack, then to what is yours', async ({ page }) => {
    await installPacksMock(page, { content: MOD_ROWS });
    const filter = page.getByLabel('Pack filter');
    await expect(filter).toBeVisible();

    await filter.selectOption('Fabulously Optimized');
    await expect(modTableRow(page, 'Sodium')).toHaveCount(1);
    await expect(modTableRow(page, 'JourneyMap')).toHaveCount(0);

    await filter.selectOption('yours');
    await expect(modTableRow(page, 'JourneyMap')).toHaveCount(1);
    await expect(modTableRow(page, 'Sodium')).toHaveCount(0);

    // It combines with the text filter.
    await filter.selectOption('Fabulously Optimized');
    await page.getByLabel('Search installed content').fill('journey');
    await expect(page.getByText('No installed content matches your search and filters.')).toBeVisible();
  });

  test('Show its mods opens the Mods tab filtered to that pack', async ({ page }) => {
    await installPacksMock(page, { content: MOD_ROWS });
    await openPacks(page);
    await page.getByTestId('pack-member-base-1').getByRole('button', { name: 'Show its mods' }).click();

    await expect(page.getByRole('button', { name: /^Mods \(/ })).toHaveAttribute('aria-current', 'page');
    await expect(page.getByLabel('Pack filter')).toHaveValue('base-1');
    await expect(modTableRow(page, 'Sodium')).toHaveCount(1);
    await expect(modTableRow(page, 'JourneyMap')).toHaveCount(0);
  });

  test('a file two packs ship shows both, and says when it would be removed', async ({ page }) => {
    await installPacksMock(page, { members: SHARED_MEMBERS, content: MOD_ROWS });
    const chip = page.getByTestId('pack-owner-chip');
    await expect(chip).toHaveCount(1);
    await expect(chip).toHaveText('Fabulously Optimized +1');
    await expect(chip).toHaveAttribute(
      'title',
      'Installed by Fabulously Optimized and Better Combat Kit. This file stays until you remove every one of them.',
    );
    // The file belongs to both, so either pack's filter shows it.
    const filter = page.getByLabel('Pack filter');
    await filter.selectOption('kit-1');
    await expect(modTableRow(page, 'Sodium')).toHaveCount(1);
    await filter.selectOption('base-1');
    await expect(modTableRow(page, 'Sodium')).toHaveCount(1);
  });

  test('Show its mods tells two packs of one title apart', async ({ page }) => {
    await installPacksMock(page, { members: SAME_TITLE_MEMBERS, content: SAME_TITLE_ROWS });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-b').getByRole('button', { name: 'Show its mods' }).click();

    const filter = page.getByLabel('Pack filter');
    await expect(filter).toHaveValue('kit-b');
    await expect(filter.locator('option[value="kit-a"]')).toHaveText('Cozy Kit (1.0.0)');
    await expect(filter.locator('option[value="kit-b"]')).toHaveText('Cozy Kit (2.0.0)');
    await expect(modTableRow(page, 'Cozy Beta')).toHaveCount(1);
    await expect(modTableRow(page, 'Cozy Alpha')).toHaveCount(0);
  });

  test('detaching the pack the list is filtered to shows every mod again', async ({ page }) => {
    await installPacksMock(page, { content: DETACH_ROWS, membersAfterApply: BASE_ONLY_MEMBERS });
    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Show its mods' }).click();
    await expect(page.getByLabel('Pack filter')).toHaveValue('kit-1');
    await expect(modTableRow(page, 'Battle Combat')).toHaveCount(1);

    await openPacks(page);
    await page.getByTestId('pack-member-kit-1').getByRole('button', { name: 'Detach' }).click();
    await page.getByRole('button', { name: 'Review detaching' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByRole('radio', { name: 'Different mods' }).click();
    await dialog.getByTestId('pack-review-apply').click();
    await expect(dialog).toBeHidden();

    await page.getByRole('button', { name: /^Mods \(/ }).click();
    await expect(page.getByLabel('Pack filter')).toHaveValue('all');
    await expect(modTableRow(page, 'Battle Combat')).toHaveCount(1);
    await expect(page.getByTestId('pack-owner-chip')).toHaveText('Fabulously Optimized');
  });

  test('an instance with no pack shows no Pack filter', async ({ page }) => {
    await installPacksMock(page, {
      members: { instance: 'test-instance', legacy: false, members: [] },
      content: MOD_ROWS,
    });
    await expect(modTableRow(page, 'Sodium')).toHaveCount(1);
    await expect(page.getByLabel('Pack filter')).toHaveCount(0);
    await expect(page.getByTestId('pack-owner-chip')).toHaveCount(0);
  });
});

// ── Browse: add a pack to an instance ────────────────────────────────────────

const PACK_ITEM = {
  id: 'optimized-survival',
  name: 'Community Optimized Survival',
  content_type: 'pack',
  download_strategy: 'curated_pack',
  source_identifier: 'optimized-survival',
  sha256: 'a'.repeat(64),
  upvotes: 0, downvotes: 0, net_score: 0, velocity: 0,
  status: 'active', is_immune: false, immunity_reason: null, allow_comments: true,
  icon_url: null, gallery_urls_json: null, date_added: null,
  compatible_versions_json: JSON.stringify([{ mc_version: '1.21', loader: 'fabric', mod_version: '1.0.0' }]),
  description: 'A test pack.', body_markdown: null, page_url: null, license_id: null,
  source_updated_at: null, modrinth_id: null,
};

const INSTANCES = [
  {
    instance_id: 'old-survival', name: 'Old Survival', minecraft_version: '1.20.1', loader: 'forge',
    loader_version: '47.2.0', is_modpack: false, is_locked: false, last_launched_at: null,
    jvm_memory_mb: 4096, jvm_gc: 'G1GC', jvm_custom_args: '', created_at: '2026-01-01T00:00:00Z',
  },
  {
    instance_id: 'optimized-world', name: 'Optimized World', minecraft_version: '1.21', loader: 'fabric',
    loader_version: '0.16.9', is_modpack: false, is_locked: false, last_launched_at: null,
    jvm_memory_mb: 4096, jvm_gc: 'G1GC', jvm_custom_args: '', created_at: '2026-01-01T00:00:00Z',
  },
];

const APPLIABLE_REVIEW = {
  plan: {
    applicable: true,
    broken: false,
    alreadyInstalled: false,
    changes: [{ path: 'mods/sodium.jar', change: 'added' }],
    decisions: [],
    issues: [],
  },
  warnings: [],
};

async function installPackPageMock(page: Page, options: { item: unknown; instances?: unknown[]; offersAdd?: boolean }) {
  await page.addInitScript((params: { item: unknown; instances: unknown; review: unknown }) => {
    const calls: { command: string; args: Record<string, unknown> }[] = [];
    const internals = {
      transformCallback() { return 1; },
      unregisterCallback() {},
      invoke(command: string, args: Record<string, unknown> = {}) {
        calls.push({ command, args });
        if (command === 'get_setting') return Promise.resolve(args.key === 'onboarding_complete' ? true : null);
        if (command === 'get_registry_status') {
          return Promise.resolve({
            has_cached_db: true, cached_tag: 'test', cached_schema_version: 9, latest_tag: 'test',
            update_available: false, checked: true, message: 'Catalog ready.',
          });
        }
        if (command.startsWith('plugin:')) return Promise.resolve(1);
        if (command === 'get_registry_item') return Promise.resolve(params.item);
        if (command === 'fetch_modrinth_project') return Promise.resolve(null);
        if (command === 'get_auth_status') return Promise.resolve(false);
        if (command === 'is_modrinth_enabled') return Promise.resolve(false);
        if (command === 'query_launch_state') return Promise.resolve([]);
        if (command === 'list_manifest_loaders' || command === 'list_manifest_mc_versions') return Promise.resolve([]);
        if (command === 'list_instances') return Promise.resolve(params.instances);
        if (command === 'pack_plan') return Promise.resolve({ reviewId: 'review-1', revision: 0, ...(params.review as object) });
        if (command === 'pack_replan') return Promise.resolve({ reviewId: 'review-1', revision: 1, ...(params.review as object) });
        if (command === 'pack_apply') return Promise.resolve({ snapshotId: 'snap-1', keptAside: [], cleanupPending: false });
        if (command === 'pack_discard') return Promise.resolve(null);
        if (command.startsWith('list_') || command.startsWith('get_')) return Promise.resolve(null);
        return Promise.resolve(null);
      },
    };
    Object.assign(window as unknown as Record<string, unknown>, {
      __TAURI_INTERNALS__: internals,
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener() {} },
      __calls: calls,
    });
    window.history.replaceState({ __agora: { type: 'mod-detail', itemId: 'optimized-survival' } }, '');
  }, { item: options.item, instances: options.instances ?? INSTANCES, review: APPLIABLE_REVIEW });
  await page.goto('/');
  if (options.offersAdd === false) {
    await expect(page.getByRole('button', { name: /Create Instance from Pack/ })).toBeVisible();
    return;
  }
  await expect(page.getByRole('button', { name: 'Add to an instance' })).toBeVisible();
}

test.describe('Browse: add to an instance', () => {
  test('offers the matching instances first and asks for a catalog pack by id', async ({ page }) => {
    await installPackPageMock(page, { item: PACK_ITEM });
    await page.getByRole('button', { name: 'Add to an instance' }).click();
    const dialog = page.getByRole('dialog', { name: 'Add Community Optimized Survival to an instance' });
    const choose = dialog.locator('[data-testid="add-pack-instances"] li button');
    // The instance already on the pack's version and loader comes first.
    await expect(choose.nth(0)).toContainText('Optimized World');
    await expect(choose.nth(1)).toContainText('Old Survival');
    await expect(choose.nth(1)).toContainText('Minecraft 1.20.1 · forge 47.2.0');

    await choose.nth(0).click();
    await expect(page.getByRole('dialog')).toContainText('Add Community Optimized Survival');
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'optimized-world',
      request: { operation: { kind: 'addCatalog', catalog: 'optimized-survival' } },
    });

    // The instance's editor may be open behind Browse; it is told to read the instance again.
    await page.evaluate(() => {
      const seen: unknown[] = [];
      (window as unknown as { __changed: unknown[] }).__changed = seen;
      window.addEventListener('agora-instance-content-changed', (event) => seen.push((event as CustomEvent).detail));
    });
    await page.getByTestId('pack-review-apply').click();
    await expect(page.getByRole('dialog')).toContainText('Added to Optimized World.');
    await expect(page.getByRole('button', { name: 'Open the instance' })).toBeVisible();
    expect(await page.evaluate(() => (window as unknown as { __changed: unknown[] }).__changed))
      .toEqual([{ instanceId: 'optimized-world' }]);
  });

  test('a locked instance is listed but cannot be chosen', async ({ page }) => {
    await installPackPageMock(page, {
      item: PACK_ITEM,
      instances: INSTANCES.map((instance) => instance.instance_id === 'old-survival' ? { ...instance, is_locked: true } : instance),
    });
    await page.getByRole('button', { name: 'Add to an instance' }).click();
    const locked = page.getByTestId('add-pack-instance-old-survival');
    await expect(locked).toBeDisabled();
    await expect(locked).toContainText('Locked. Unlock it on its page to add packs.');
    await expect(page.getByTestId('add-pack-instance-optimized-world')).toBeEnabled();
  });

  test('a pack whose source the merge cannot take offers no Add to an instance', async ({ page }) => {
    await installPackPageMock(page, {
      item: { ...PACK_ITEM, download_strategy: 'github_release', source_identifier: 'owner/repo' },
      offersAdd: false,
    });
    await expect(page.getByRole('button', { name: 'Add to an instance' })).toHaveCount(0);
  });

  test('asks for a content-source pack through the catalog, so the curator check runs', async ({ page }) => {
    await installPackPageMock(page, {
      item: {
        ...PACK_ITEM,
        id: 'provider-kit',
        name: 'Provider Kit',
        download_strategy: 'provider_pack',
        source_identifier: 'modrinth:provider-kit@v3',
      },
    });
    await page.getByRole('button', { name: 'Add to an instance' }).click();
    const dialog = page.getByRole('dialog', { name: /to an instance/ });
    await dialog.getByRole('button', { name: /Optimized World/ }).click();
    expect((await callsOf(page, 'pack_plan'))[0]).toEqual({
      instanceId: 'optimized-world',
      // The core resolves the version the curators pinned and checks it is still what they reviewed.
      request: { operation: { kind: 'addCatalog', catalog: 'provider-kit' } },
    });
  });
});

// ── Something else changes the instance ──────────────────────────────────────

/** The instance after another screen added a Kit to it. */
const MEMBERS_WITH_A_NEW_KIT = {
  instance: 'test-instance',
  legacy: false,
  members: [
    ...MEMBERS.members,
    {
      member_id: 'kit-new',
      role: 'merged',
      kit: true,
      source: { provider: 'modrinth', project: 'cozy-kit', display_name: 'Cozy Kit' },
      revision: { version_id: 'v1', version_number: '1.0.0', archive_sha256: null },
      pins: PINS,
      adapted_to: null,
      installed_at: '2026-10-04T10:00:00Z',
      baseline: [{ path: 'mods/cozy.jar', sha256: 'f'.repeat(64), size: 10 }],
    },
  ],
};

test.describe('the Packs list follows the instance', () => {
  test('a pack added elsewhere shows up without reopening the tab', async ({ page }) => {
    await installPacksMock(page);
    await openPacks(page);
    const cards = page.locator('[data-testid^="pack-member-"]');
    await expect(cards).toHaveCount(2);
    const listed = (await callsOf(page, 'pack_list')).length;

    // Browse's "Add to an instance" announces the change on this event.
    await page.evaluate((members) => {
      (window as unknown as { __setPackMembers: (next: unknown) => void }).__setPackMembers(members);
      window.dispatchEvent(new CustomEvent('agora-instance-content-changed', { detail: { instanceId: 'test-instance' } }));
    }, MEMBERS_WITH_A_NEW_KIT);

    await expect(page.getByTestId('pack-member-kit-new')).toBeVisible();
    await expect(cards).toHaveCount(3);
    await expect.poll(async () => (await callsOf(page, 'pack_list')).length).toBeGreaterThan(listed);
  });
});
