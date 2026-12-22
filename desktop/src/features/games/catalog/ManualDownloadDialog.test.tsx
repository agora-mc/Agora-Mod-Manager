import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const pickOpenFile = vi.hoisted(() => vi.fn());
const openExternalUrl = vi.hoisted(() => vi.fn());
vi.mock('@/lib/tauri', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/tauri')>()),
  pickOpenFile,
  openExternalUrl,
}));
const installCatalogEntry = vi.hoisted(() => vi.fn());
const lookupManualDownload = vi.hoisted(() => vi.fn());
vi.mock('./api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./api')>()),
  installCatalogEntry,
  lookupManualDownload,
}));
const showToast = vi.hoisted(() => vi.fn());
vi.mock('@/components/Toast', () => ({ showToast }));

import { ManualDownloadDialog } from './ManualDownloadDialog';

const entry = {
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
  contentType: 'mod',
  upvotes: 0,
  downvotes: 0,
  netScore: 0,
  isImmune: false,
  voteIssueNumber: null,
  curatorNote: null,
  categories: [],
  dateAdded: null,
};

const FILE = 'D:/Downloads/Address Library-32444-1.6.1170-1700000000.zip';

function renderDialog(props: Partial<Parameters<typeof ManualDownloadDialog>[0]> = {}) {
  return render(
    <ManualDownloadDialog
      entry={entry}
      open
      onOpenChange={() => undefined}
      gameId="skyrim-se"
      instanceId="inst-1"
      installAnyway={false}
      onInstalled={() => undefined}
      {...props}
    />,
  );
}

describe('ManualDownloadDialog', () => {
  beforeEach(() => {
    pickOpenFile.mockReset();
    openExternalUrl.mockReset();
    installCatalogEntry.mockReset();
    lookupManualDownload.mockReset();
    lookupManualDownload.mockResolvedValue(null);
    showToast.mockReset();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('says where the mod is, what to do, and offers the page and the file picker', () => {
    renderDialog();
    expect(screen.getByRole('dialog')).toHaveTextContent('Download Address Library for SKSE Plugins yourself');
    expect(screen.getByRole('dialog')).toHaveTextContent(
      "Address Library for SKSE Plugins is on nexusmods.com, which Agora doesn't download from. Open the page, download the file, then choose it here.",
    );
    expect(screen.getByText('Main file: All in one (1.6.x)')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Open page' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Choose file…' })).toBeInTheDocument();
  });

  it('says Agora will look in Downloads once the page is open', () => {
    renderDialog();
    expect(
      screen.getByText('Agora will look for it in your Downloads folder once you open the page.'),
    ).toBeInTheDocument();
  });

  it('opens the page through the external-link helper', () => {
    renderDialog();
    fireEvent.click(screen.getByRole('button', { name: 'Open page' }));
    expect(openExternalUrl).toHaveBeenCalledWith(entry.pageUrl);
  });

  it('chooses a file, asks about the missing checksum, then installs it', async () => {
    pickOpenFile.mockResolvedValue(FILE);
    installCatalogEntry
      .mockResolvedValueOnce({
        state: 'needs_checksum',
        itemId: entry.id,
        itemName: entry.name,
        pageUrl: entry.pageUrl,
        asset: '*-32444-*.zip',
        fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
        hint: 'Main file: All in one (1.6.x)',
      })
      .mockResolvedValueOnce({
        state: 'placed',
        itemId: entry.id,
        itemName: entry.name,
        instanceId: 'inst-1',
        source: `the page at ${entry.pageUrl}`,
        fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
        release: null,
        size: 100,
        frameworks: [],
        unmetFrameworks: [],
        warnings: [],
        contentItemId: 'content-1',
        mountPath: 'Data',
        storedSize: 100,
        hash: { sha256: 'a'.repeat(64), verified: false, basis: 'not verified', confirmedPast: null },
      });
    const onInstalled = vi.fn();
    const onOpenChange = vi.fn();
    renderDialog({ onInstalled, onOpenChange });

    fireEvent.click(screen.getByRole('button', { name: 'Choose file…' }));
    const notice = await screen.findByTestId('manual-no-checksum');
    expect(notice).toHaveTextContent(
      "nexusmods.com doesn't publish a checksum, so Agora couldn't check this file. Only install a file you downloaded from the page above.",
    );
    expect(installCatalogEntry).toHaveBeenLastCalledWith(
      expect.objectContaining({ filePath: FILE, confirmNoChecksum: false }),
    );

    fireEvent.click(screen.getByRole('button', { name: 'Install' }));
    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(installCatalogEntry).toHaveBeenLastCalledWith(
      expect.objectContaining({ filePath: FILE, confirmNoChecksum: true }),
    );
    expect(onInstalled).toHaveBeenCalled();
  });

  it('asks before installing a file whose name does not match', async () => {
    pickOpenFile.mockResolvedValue('D:/Downloads/something-else.zip');
    installCatalogEntry
      .mockResolvedValueOnce({
        state: 'wrong_file_name',
        itemId: entry.id,
        itemName: entry.name,
        pageUrl: entry.pageUrl,
        asset: '*-32444-*.zip',
        fileName: 'something-else.zip',
        hint: null,
      })
      .mockResolvedValueOnce({
        state: 'placed',
        itemId: entry.id,
        itemName: entry.name,
        instanceId: 'inst-1',
        source: `the page at ${entry.pageUrl}`,
        fileName: 'something-else.zip',
        release: null,
        size: 100,
        frameworks: [],
        unmetFrameworks: [],
        warnings: [],
        contentItemId: 'content-1',
        mountPath: 'Data',
        storedSize: 100,
        hash: { sha256: 'a'.repeat(64), verified: false, basis: 'not verified', confirmedPast: null },
      });
    const onOpenChange = vi.fn();
    renderDialog({ onOpenChange });

    fireEvent.click(screen.getByRole('button', { name: 'Choose file…' }));
    const notice = await screen.findByTestId('manual-wrong-name');
    expect(notice).toHaveTextContent(
      "This doesn't look like Address Library for SKSE Plugins's file. Agora expected a name like *-32444-*.zip.",
    );

    fireEvent.click(screen.getByRole('button', { name: 'Install anyway' }));
    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(installCatalogEntry).toHaveBeenLastCalledWith(
      expect.objectContaining({ filePath: 'D:/Downloads/something-else.zip', installAnyway: true }),
    );
  });

  it('offers Install anyway when the entry does not list this instance’s store or version', async () => {
    pickOpenFile.mockResolvedValue(FILE);
    installCatalogEntry
      .mockRejectedValueOnce({
        code: 'core_failed',
        message:
          "'address-library' supports 1.5.*, 1.6.*, 1.7.* on steam/gog. This instance is skyrim-se 1.7.104.0 on direct, which none of those matches.",
        coreCode: 'ERR_CATALOG_NO_COMPATIBLE_ENTRY',
      })
      .mockResolvedValueOnce({
        state: 'placed',
        itemId: entry.id,
        itemName: entry.name,
        instanceId: 'inst-1',
        source: `the page at ${entry.pageUrl}`,
        fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
        release: null,
        size: 100,
        frameworks: [],
        unmetFrameworks: [],
        warnings: ["'address-library' supports 1.6.* on steam. This instance is skyrim-se 1.7.104.0 on direct, which none of those matches. The mod may not work."],
        contentItemId: 'content-1',
        mountPath: 'Data',
        storedSize: 100,
        hash: { sha256: 'a'.repeat(64), verified: false, basis: 'not verified', confirmedPast: null },
      });
    renderDialog();

    fireEvent.click(screen.getByRole('button', { name: 'Choose file…' }));
    const notice = await screen.findByTestId('manual-compatibility');
    expect(notice).toHaveTextContent('This instance is skyrim-se 1.7.104.0 on direct');
    expect(notice).toHaveTextContent('This mod lists other game versions or stores. It may not work with yours.');

    fireEvent.click(screen.getByRole('button', { name: 'Install anyway' }));
    await screen.findByTestId('manual-installed');
    expect(installCatalogEntry).toHaveBeenLastCalledWith(
      expect.objectContaining({ filePath: FILE, ignoreCompatibility: true }),
    );
    expect(screen.getByTestId('manual-installed')).toHaveTextContent('The mod may not work.');
  });

  it('shows a cancelled picker as nothing, not an error', async () => {
    pickOpenFile.mockResolvedValue(null);
    renderDialog();
    fireEvent.click(screen.getByRole('button', { name: 'Choose file…' }));
    await waitFor(() => expect(pickOpenFile).toHaveBeenCalled());
    expect(installCatalogEntry).not.toHaveBeenCalled();
    expect(screen.queryByTestId('manual-error')).not.toBeInTheDocument();
  });

  const placed = {
    state: 'placed',
    itemId: entry.id,
    itemName: entry.name,
    instanceId: 'inst-1',
    source: `the page at ${entry.pageUrl}`,
    fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
    release: null,
    size: 100,
    frameworks: [],
    unmetFrameworks: [],
    warnings: [] as string[],
    contentItemId: 'content-1',
    mountPath: 'Data',
    storedSize: 100,
    hash: { sha256: 'a'.repeat(64), verified: false, basis: 'not verified', confirmedPast: null },
  };

  it('closes the dialog and shows the app toast when the install has nothing to say', async () => {
    pickOpenFile.mockResolvedValue(FILE);
    installCatalogEntry.mockResolvedValueOnce(placed);
    const onOpenChange = vi.fn();
    const onInstalled = vi.fn();
    renderDialog({ onOpenChange, onInstalled });

    fireEvent.click(screen.getByRole('button', { name: 'Choose file…' }));

    await waitFor(() => expect(onOpenChange).toHaveBeenCalledWith(false));
    expect(showToast).toHaveBeenCalledWith('Installed Address Library for SKSE Plugins.');
    expect(onInstalled).toHaveBeenCalled();
    expect(screen.queryByTestId('manual-installed')).not.toBeInTheDocument();
  });

  it('stays open to show the warnings an install carried', async () => {
    pickOpenFile.mockResolvedValue(FILE);
    installCatalogEntry.mockResolvedValueOnce({
      ...placed,
      warnings: ['The mod may not work with this game version.'],
    });
    const onOpenChange = vi.fn();
    renderDialog({ onOpenChange });

    fireEvent.click(screen.getByRole('button', { name: 'Choose file…' }));

    const done = await screen.findByTestId('manual-installed');
    expect(done).toHaveTextContent('The mod may not work with this game version.');
    expect(showToast).not.toHaveBeenCalled();
    expect(onOpenChange).not.toHaveBeenCalled();
  });

  it('looks in Downloads only after the page is opened, then every two seconds', async () => {
    vi.useFakeTimers();
    renderDialog();

    // Nothing is looked at until the player asks for the page.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6000);
    });
    expect(lookupManualDownload).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole('button', { name: 'Open page' }));
    await act(async () => {});
    expect(screen.getByText('Looking in your Downloads folder…')).toBeInTheDocument();
    expect(lookupManualDownload).toHaveBeenCalledTimes(1);
    expect(lookupManualDownload).toHaveBeenCalledWith({
      gameId: 'skyrim-se',
      instanceId: 'inst-1',
      entryId: 'address-library',
    });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(lookupManualDownload).toHaveBeenCalledTimes(2);
  });

  it('offers the file it finds, and installs it only when the player clicks Install', async () => {
    vi.useFakeTimers();
    lookupManualDownload.mockResolvedValue({
      fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
      path: FILE,
      size: 1024,
    });
    installCatalogEntry.mockResolvedValue({
      state: 'needs_checksum',
      itemId: entry.id,
      itemName: entry.name,
      pageUrl: entry.pageUrl,
      asset: '*-32444-*.zip',
      fileName: 'Address Library-32444-1.6.1170-1700000000.zip',
      hint: null,
    });
    renderDialog();

    fireEvent.click(screen.getByRole('button', { name: 'Open page' }));
    await act(async () => {});

    const found = screen.getByTestId('manual-found');
    expect(found).toHaveTextContent(
      'Found Address Library-32444-1.6.1170-1700000000.zip in your Downloads folder.',
    );
    // Nothing is installed by finding it.
    expect(installCatalogEntry).not.toHaveBeenCalled();
    // The look stops at the file it found.
    const calls = lookupManualDownload.mock.calls.length;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6000);
    });
    expect(lookupManualDownload).toHaveBeenCalledTimes(calls);

    fireEvent.click(screen.getByTestId('manual-found-install'));
    await act(async () => {});
    expect(installCatalogEntry).toHaveBeenCalledWith(
      expect.objectContaining({ filePath: FILE, confirmNoChecksum: false, installAnyway: false }),
    );
    // The same install as choosing the file: the page publishes no checksum, so it asks.
    expect(screen.getByTestId('manual-no-checksum')).toBeInTheDocument();
  });

  it('keeps looking quietly when the Downloads folder cannot be read', async () => {
    vi.useFakeTimers();
    lookupManualDownload.mockRejectedValue({
      code: 'core_failed',
      message: 'cannot read the downloads folder',
    });
    renderDialog();

    fireEvent.click(screen.getByRole('button', { name: 'Open page' }));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6000);
    });

    expect(lookupManualDownload.mock.calls.length).toBeGreaterThanOrEqual(3);
    expect(screen.queryByTestId('manual-error')).not.toBeInTheDocument();
    expect(screen.getByText('Looking in your Downloads folder…')).toBeInTheDocument();
  });
});
