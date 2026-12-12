/**
 * A game's mod page: Minecraft's mod page for one catalog entry, with "What Install will do" in
 * plain words (never a file-name pattern as a file name), links to the frameworks it needs, the
 * curators' note, the Community votes, and the Browse card's install.
 */
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { GameModPage } from './GameModPage';
import { forgetInstallTargets, rememberInstallTarget } from './installTarget';
import { forgetVotes } from '@/components/governance/voteStore';

const NEXUS = 'https://www.nexusmods.com/skyrimspecialedition/mods/32444?tab=files&file_id=123456789&nmm=1&very=long';

const base = {
  author: 'Team',
  status: 'ok',
  contentType: 'mod',
  upvotes: 5,
  downvotes: 1,
  netScore: 4,
  isImmune: false,
  voteIssueNumber: 12,
  curatorNote: null,
  categories: [],
  dateAdded: '2026-03-04',
};

const skse = {
  ...base,
  id: 'skse64',
  name: 'SKSE64',
  description: 'The script extender.',
  downloadStrategy: 'github_release',
  pageUrl: 'https://github.com/ianpatt/skse64',
  compatibility: [{ stores: ['steam'], gameVersions: ['1.6.1170'], requires: [], asset: 'skse64_*.7z', downloadHint: null }],
};

const address = {
  ...base,
  id: 'address-library',
  name: 'Address Library for SKSE Plugins',
  description: 'Offsets for plugins.',
  downloadStrategy: 'manual_link',
  pageUrl: NEXUS,
  curatorNote: 'Pick the All in one file.',
  categories: [{ id: 'frameworks', community: false }, { id: 'utilities', community: true }],
  compatibility: [{
    stores: ['steam', 'gog'],
    gameVersions: ['1.6.*'],
    requires: [{ framework: 'skse', name: 'Skyrim Script Extender', minVersion: '2.2' }],
    asset: '*-32444-*.zip',
    downloadHint: null,
  }],
};

const listing = {
  entries: [skse, address],
  instances: [{ instanceId: 'inst-1', name: 'Grounded' }, { instanceId: 'inst-2', name: 'Survival' }],
};

function plan(itemId: string, extra: Record<string, unknown>) {
  return {
    state: 'dry_run',
    itemId,
    itemName: itemId,
    instanceId: 'inst-1',
    release: null,
    size: null,
    frameworks: [],
    unmetFrameworks: [],
    warnings: [],
    ...extra,
  };
}

function backend(dryRun: (request: Record<string, unknown>) => unknown) {
  invokeMock.mockImplementation(async (command: string, args: { request?: Record<string, unknown> }) => {
    if (command === 'games_catalog_list') return listing;
    if (command === 'get_auth_status') return false;
    if (command === 'games_catalog_install') return dryRun(args.request ?? {});
    return null;
  });
}

const requests = () =>
  invokeMock.mock.calls.filter(([command]) => command === 'games_catalog_install').map(([, args]) => args.request);

function open(entryId: string, onOpenEntry = vi.fn()) {
  render(
    <GameModPage gameId="skyrim-se" gameName="Skyrim SE" entryId={entryId} onBack={vi.fn()} onOpenEntry={onOpenEntry} />,
  );
  return onOpenEntry;
}

describe('GameModPage', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    forgetInstallTargets();
    forgetVotes();
  });

  it('a GitHub entry: where it comes from, the file, the checks, and nothing else needed', async () => {
    backend(() => plan('skse64', { source: 'GitHub ianpatt/skse64 release v2.2.6', fileName: 'skse64_2_02_06.7z', release: 'v2.2.6', size: 2048 }));
    open('skse64');

    expect(await screen.findByRole('heading', { name: 'SKSE64' })).toBeInTheDocument();
    expect(screen.getByText('Agora Curated')).toBeInTheDocument();
    const box = await screen.findByTestId('install-plan');
    await waitFor(() => expect(box).toHaveTextContent('GitHub: ianpatt/skse64, release v2.2.6'));
    expect(box).toHaveTextContent('For Grounded.');
    expect(box).toHaveTextContent('skse64_2_02_06.7z');
    expect(box).toHaveTextContent('checks the download against the checksum GitHub publishes');
    expect(box).toHaveTextContent('Nothing else: it works on its own.');
    // A plan, not an install, and without the overrides.
    expect(requests()[0]).toMatchObject({ entryId: 'skse64', instanceId: 'inst-1', dryRun: true, allowMissingFrameworks: false, installAnyway: false });
  });

  it('a Nexus entry: no pattern as a file name, no checksum published, and the framework it lacks links to its page', async () => {
    backend(() => plan('address-library', {
      source: `the page at ${NEXUS}`,
      fileName: '*-32444-*.zip',
      unmetFrameworks: [{
        framework: 'skse',
        name: 'Skyrim Script Extender',
        minVersion: '2.2',
        problem: 'absent',
        foundVersion: null,
        message: "This mod needs Skyrim Script Extender 2.2 or newer, and this instance doesn't have it.",
        catalogEntry: { id: 'skse64', name: 'SKSE64' },
      }],
    }));
    const onOpenEntry = open('address-library');

    const box = await screen.findByTestId('install-plan');
    await waitFor(() => expect(box).toHaveTextContent('nexusmods.com'));
    expect(box).not.toHaveTextContent('*-32444-*');
    expect(box).toHaveTextContent('The Address Library for SKSE Plugins file you download from nexusmods.com (a .zip file).');
    expect(box).toHaveTextContent('No checksum published.');
    expect(box).toHaveTextContent('reports it as not verified');
    // The long address wraps rather than running out of the box.
    const link = within(box).getByRole('button', { name: `${NEXUS} ↗` });
    expect(link.className).toMatch(/overflow-wrap:anywhere/);
    const frameworks = within(box).getByTestId('install-plan-frameworks');
    expect(frameworks).toHaveTextContent("needs Skyrim Script Extender 2.2 or newer, and this instance doesn't have it");
    fireEvent.click(within(frameworks).getByRole('button', { name: 'Open SKSE64' }));
    expect(onOpenEntry).toHaveBeenCalledWith('skse64');
  });

  it('a framework the instance has is named with its version', async () => {
    backend(() => plan('address-library', {
      source: `the page at ${NEXUS}`,
      fileName: '*-32444-*.zip',
      frameworks: [{ framework: 'skse', name: 'Skyrim Script Extender', minVersion: '2.2', foundVersion: '2.2.6' }],
    }));
    open('address-library');
    const frameworks = await screen.findByTestId('install-plan-frameworks');
    expect(frameworks).toHaveTextContent('Skyrim Script Extender 2.2 or newer: Grounded has 2.2.6.');
  });

  it('plans again for the instance chosen, and remembers it', async () => {
    rememberInstallTarget('skyrim-se', 'inst-2');
    backend((request) => plan('skse64', { source: 'GitHub ianpatt/skse64 release v1', fileName: 'a.7z', instanceId: request.instanceId }));
    open('skse64');
    await waitFor(() => expect(requests()).toHaveLength(1));
    expect(requests()[0]).toMatchObject({ instanceId: 'inst-2' });
    fireEvent.change(screen.getByRole('combobox', { name: 'Install into' }), { target: { value: 'inst-1' } });
    await waitFor(() => expect(requests()).toHaveLength(2));
    expect(requests()[1]).toMatchObject({ instanceId: 'inst-1' });
  });

  it('a version mismatch is said in the box, with the plain warning', async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === 'games_catalog_list') return listing;
      if (command === 'get_auth_status') return false;
      if (command === 'games_catalog_install') {
        throw { code: 'core_failed', message: "'skse64' supports 1.6.1170 on steam. This instance is skyrim-se 1.5.97 on gog.", coreCode: 'ERR_CATALOG_NO_COMPATIBLE_ENTRY' };
      }
      return null;
    });
    open('skse64');
    const box = await screen.findByTestId('install-plan');
    await waitFor(() => expect(within(box).getByRole('alert')).toHaveTextContent('This mod lists other game versions or stores.'));
  });

  it('Needs links to the framework’s page; the Agora tab has the note and the categories', async () => {
    backend(() => plan('address-library', { source: `the page at ${NEXUS}`, fileName: '*-32444-*.zip' }));
    const onOpenEntry = open('address-library');
    const needs = await screen.findByTestId('game-mod-needs');
    fireEvent.click(within(needs).getByRole('button', { name: 'Skyrim Script Extender 2.2 or newer' }));
    expect(onOpenEntry).toHaveBeenCalledWith('skse64');
    expect(needs).toHaveTextContent('(in the catalog as SKSE64)');

    fireEvent.click(screen.getByRole('button', { name: 'Agora' }));
    const agora = screen.getByTestId('game-mod-agora');
    expect(agora).toHaveTextContent('Pick the All in one file.');
    expect(agora).toHaveTextContent('frameworks');
    expect(agora).toHaveTextContent('Suggested by the community');
  });

  it('Install is the card’s install: a GitHub entry installs, a Nexus entry opens the dialog', async () => {
    backend((request) => request.dryRun
      ? plan('skse64', { source: 'GitHub ianpatt/skse64 release v1', fileName: 'a.7z' })
      : {
          ...plan('skse64', { source: 'GitHub ianpatt/skse64 release v1', fileName: 'a.7z' }),
          state: 'placed', contentItemId: 'c', mountPath: 'Data', storedSize: 1,
          hash: { sha256: 'ab'.repeat(32), verified: true, basis: 'GitHub published it.', confirmedPast: null },
        });
    open('skse64');
    fireEvent.click(await screen.findByRole('button', { name: 'Install' }));
    expect(await screen.findByTestId('catalog-placed')).toHaveTextContent('Installed skse64 into Data.');
    expect(requests().some((request) => request.dryRun === false)).toBe(true);
  });

  it('Community: signed out, the arrows are off and the page says how to vote', async () => {
    backend(() => plan('skse64', { source: 'GitHub ianpatt/skse64 release v1', fileName: 'a.7z' }));
    open('skse64');
    const community = await screen.findByTestId('game-mod-community');
    await waitFor(() => expect(community).toHaveTextContent('Sign in with GitHub in Settings to vote.'));
    expect(within(community).getByRole('button', { name: 'Upvote SKSE64. 5 upvotes.' })).toBeDisabled();
    expect(invokeMock.mock.calls.some(([command]) => command === 'get_item_vote')).toBe(false);
  });

  it('says so when the entry is no longer in the catalog', async () => {
    backend(() => null);
    open('gone');
    expect(await screen.findByTestId('game-mod-missing')).toHaveTextContent('isn’t in the Skyrim SE catalog anymore'.replace('’', "'"));
  });
});
