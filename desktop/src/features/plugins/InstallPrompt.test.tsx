// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen, within } from '@testing-library/react';
import { InstallPrompt } from './InstallPrompt';
import type { InstallPreview } from './types';

function preview(over: Partial<InstallPreview> = {}): InstallPreview {
  return {
    manifest: {
      manifest: 1,
      id: 'acme.one',
      name: 'One',
      version: '1.0.0',
      license: 'MIT',
      network: { hosts: [] },
    },
    requiredCapabilities: [],
    optionalCapabilities: [],
    unsupportedCapabilities: [],
    replacesVersion: null,
    addedCapabilities: [],
    addedHosts: [],
    updateSource: null,
    migratesData: false,
    fileCount: 1,
    uncompressedBytes: 10,
    runsCode: true,
    addsCode: true,
    codeChanged: true,
    ...over,
  } as unknown as InstallPreview;
}

function renderPrompt(previewValue: InstallPreview, onConfirm = vi.fn()) {
  render(
    <InstallPrompt
      preview={previewValue}
      development={false}
      busy={false}
      onCancel={vi.fn()}
      onConfirm={onConfirm}
    />,
  );
  return onConfirm;
}

describe('the install prompt code question', () => {
  it('explains an official plugin that names what its code is for', () => {
    const value = preview({
      official: true,
      manifest: {
        manifest: 1,
        id: 'agora.one',
        name: 'One',
        version: '1.0.0',
        license: 'MIT',
        apiRange: '>=0.1, <0.2',
        withoutCode: 'Sorting will not work.',
      },
    });
    renderPrompt(value);

    expect(screen.getByText('One runs code')).toBeInTheDocument();
    expect(
      screen.getByText('Official Agora plugin: allowing its code is recommended.'),
    ).toBeInTheDocument();
    expect(screen.getByText('Without its code: Sorting will not work.')).toBeInTheDocument();
    expect(screen.getByText('You can allow it later in Settings > Plugins.')).toBeInTheDocument();
    expect(
      screen.getByRole('button', { name: 'Install and allow code (recommended)' }),
    ).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Install without running code' })).toBeInTheDocument();
  });

  it('quotes a community plugin in its own words', () => {
    const value = preview({
      official: false,
      manifest: {
        manifest: 1,
        id: 'acme.one',
        name: 'One',
        version: '1.0.0',
        license: 'MIT',
        apiRange: '>=0.1, <0.2',
        withoutCode: 'The charts stay empty.',
      },
    });
    renderPrompt(value);

    expect(
      screen.getByText(
        'Without its code, One will be missing features. The plugin says: “The charts stay empty.”',
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/Official Agora plugin/),
    ).toBeNull();
    expect(screen.getByRole('button', { name: 'Install and allow code' })).toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: /\(recommended\)/ }),
    ).toBeNull();
  });

  it('says only that features will be missing when the author gave no sentence', () => {
    renderPrompt(preview({ official: false }));

    expect(
      screen.getByText(
        'Without its code, One will be missing the features its code provides.',
      ),
    ).toBeInTheDocument();
  });

  it('asks about a dependency that runs code, and offers both answers', () => {
    const dependency = preview({
      official: true,
      manifest: {
        manifest: 1,
        id: 'agora.dep',
        name: 'Dep',
        version: '2.0.0',
        license: 'MIT',
        apiRange: '>=0.1, <0.2',
        withoutCode: 'Its checks do not run.',
      },
    });
    const value = preview({ official: true, runsCode: false, alsoInstalls: [dependency] });
    renderPrompt(value);

    expect(screen.getByText('Dep runs code')).toBeInTheDocument();
    expect(
      screen.getByRole('button', { name: 'Install and allow code (recommended)' }),
    ).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Install without running code' })).toBeInTheDocument();
  });

  it('does not recommend allowing code when no package is official', () => {
    const value = preview({ official: false });
    renderPrompt(value);

    expect(screen.getByRole('button', { name: 'Install and allow code' })).toBeInTheDocument();
    const withoutCode = screen.getByRole('button', { name: 'Install without running code' });
    expect(withoutCode).toHaveClass('bg-secondary');
    expect(withoutCode).not.toHaveClass('border-input');
  });

  it('sends the two answers to onConfirm', () => {
    const onConfirm = renderPrompt(preview({ official: true }));

    fireEvent.click(screen.getByRole('button', { name: 'Install and allow code (recommended)' }));
    expect(onConfirm).toHaveBeenLastCalledWith(true);

    fireEvent.click(screen.getByRole('button', { name: 'Install without running code' }));
    expect(onConfirm).toHaveBeenLastCalledWith(false);
  });
});

describe('the compact install prompt', () => {
  const skyrim = preview({
    official: true,
    runsCode: false,
    manifest: {
      manifest: 1,
      id: 'agora.skyrim-se',
      name: 'Skyrim Special Edition',
      version: '0.1.0',
      license: 'GPL-3.0-only',
      apiRange: '>=0.1, <0.2',
      source: 'https://example.invalid/skyrim-se',
      description: 'Adds Skyrim Special Edition to Agora.',
      network: { hosts: [] },
    },
    requiredCapabilities: [
      { name: 'game:define', summary: 'Define games: their stores, versions, folders and how to launch them', isMutating: false },
    ],
    alsoInstalls: [
      preview({
        official: true,
        manifest: {
          manifest: 1,
          id: 'agora.creation-engine',
          name: 'Creation Engine',
          version: '0.1.0',
          license: 'GPL-3.0-only',
          apiRange: '>=0.1, <0.2',
          description: "Shared rules for games built on Bethesda's Creation Engine.",
          network: { hosts: ['api.github.com'] },
          withoutCode: "Sort, masterlist updates and the plugin list's checks won't work.",
        },
        requiredCapabilities: [
          { name: 'game:define', summary: 'Define games: their stores, versions, folders and how to launch them', isMutating: false },
          { name: 'game:read', summary: 'Read the files in your game instances, including their mods and settings.', isMutating: false },
          { name: 'network', summary: 'Reach the internet, subject to your network settings', isMutating: false },
          { name: 'game:write', summary: 'Add files to your game instances.', isMutating: true },
        ],
      }),
    ],
  });

  it('shows one chip per permission across the set, with hosts on the Internet chip', () => {
    renderPrompt(skyrim);

    const chips = within(screen.getByRole('list', { name: 'Needs permission to' })).getAllByRole('listitem');
    expect(chips.map((chip) => chip.textContent)).toEqual([
      'Define games',
      'Read game files',
      'Internet: api.github.com',
      'Add files to games',
    ]);
    // The full sentence is still there, as the chip's tooltip.
    expect(chips[1]).toHaveAttribute('title', 'Read the files in your game instances, including their mods and settings.');
    // A permission that makes changes is set apart.
    expect(chips[3].className).toContain('amber');
    expect(screen.getByText('Also installs Creation Engine 0.1.0')).toBeInTheDocument();
    expect(screen.getByText('Needed by Skyrim Special Edition')).toBeInTheDocument();
  });

  it('keeps the full sentences, licence and source folded under More info', () => {
    renderPrompt(skyrim);

    expect(screen.queryByText('It needs permission to:')).toBeNull();
    expect(screen.queryByText(/GPL-3\.0-only/)).toBeNull();

    const toggle = screen.getByRole('button', { name: 'More info' });
    expect(toggle).toHaveAttribute('aria-expanded', 'false');
    fireEvent.click(toggle);

    expect(screen.getByRole('button', { name: 'Less info' })).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getAllByText('It needs permission to:')).toHaveLength(2);
    expect(screen.getByText('GPL-3.0-only · https://example.invalid/skyrim-se')).toBeInTheDocument();
    expect(screen.getByText('It may contact: api.github.com')).toBeInTheDocument();
    expect(screen.getByText('(makes changes)')).toBeInTheDocument();
  });

  it('marks only an official package as official, not one that merely needs an official one', () => {
    const community = preview({
      official: false,
      runsCode: false,
      alsoInstalls: [preview({ official: true, runsCode: false })],
    });
    renderPrompt(community);

    expect(screen.queryByText('Official')).toBeNull();
  });

  it('turns a plugin that can reach any website into a warning chip', () => {
    renderPrompt(
      preview({
        runsCode: false,
        manifest: { manifest: 1, id: 'acme.one', name: 'One', version: '1.0.0', license: 'MIT', apiRange: '>=0.1, <0.2', network: { hosts: ['*'] } },
        requiredCapabilities: [{ name: 'network', summary: 'Reach the internet', isMutating: false }],
      }),
    );

    const chip = within(screen.getByRole('list', { name: 'Needs permission to' })).getByRole('listitem');
    expect(chip).toHaveTextContent('Any website');
    expect(chip.className).toContain('amber');
  });

  it('says so when nothing is asked for', () => {
    renderPrompt(preview({ runsCode: false }));

    expect(screen.getByText('Asks for no permissions.')).toBeInTheDocument();
  });
});
