import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { ConfirmProvider } from '@/components/ui/confirm';
import { TooltipProvider } from '@/components/ui/tooltip';
import { InstanceContentTab } from './InstanceContentTab';

/** Replies by command name. A function is called with the command's arguments. */
let replies: Record<string, (args: Record<string, unknown>) => unknown>;

function route() {
  invokeMock.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
    const reply = replies[command];
    if (!reply) throw new Error(`unmocked command in a content test: ${command}`);
    return reply(args);
  });
}

const rowA = {
  position: 1,
  itemId: 'aaaa1111',
  layerId: 'content:aaaa1111',
  name: 'Odin Patch',
  sourceKind: 'archive',
  sourceLabel: 'Archive: odin.zip',
  enabled: true,
  mountPath: 'Data',
  sourcePath: '',
};

const rowB = {
  position: 2,
  itemId: 'bbbb2222',
  layerId: 'content:bbbb2222',
  name: 'Texture Pack',
  sourceKind: 'folder',
  sourceLabel: 'Folder: textures',
  enabled: false,
  mountPath: '',
  sourcePath: 'textures',
};

/** A row of `games_library_list`, tied to no game unless the test says otherwise. */
function libraryRow(itemId: string, name: string, gameIds: string[] = [], extra: Record<string, unknown> = {}) {
  return {
    itemId,
    name,
    description: null,
    version: null,
    gameId: gameIds.length === 1 ? gameIds[0] : null,
    gameIds,
    pageUrl: null,
    iconSha256: null,
    sourceKind: 'archive',
    sourceLabel: 'Archive: sky.7z',
    catalogStrategy: null,
    instances: [],
    fileCount: 4,
    totalSize: 2048,
    addedAtUnixMs: 1,
    pluginFiles: [],
    hasInstaller: false,
    ...extra,
  };
}

const storeOther = libraryRow('cccc3333', 'Sky Mod');

function libraryReply(...items: unknown[]) {
  return { items, damaged: [], warnings: [] };
}

/** The tab, with the tooltip host the app gives it (a row carries one on "View in library"). */
function mountTab(props: { onOpenLibrary?: (itemId: string) => void } = {}) {
  return render(
    <ConfirmProvider>
      <TooltipProvider delayDuration={0}>
        <InstanceContentTab gameId="skyrim-se" instanceId="inst-1" {...props} />
      </TooltipProvider>
    </ConfirmProvider>,
  );
}

const PICKER = 'Library items for this game';

/** The rows of the "Add from your library" picker, in the order they are shown. */
function addChoices(): HTMLElement[] {
  return within(screen.getByRole('listbox', { name: PICKER })).getAllByRole('option');
}

/** The names on the picker's rows, in the order they are shown. */
function addChoiceNames(): string[] {
  return screen.getAllByTestId('library-choice-name').map((node) => node.textContent ?? '');
}

/** The box a picker row draws beside its name: decoration, so it is found by its test id. */
function boxIn(row: HTMLElement): HTMLElement {
  return within(row).getByTestId('library-choice-box');
}

/** The lines of a picker row: the name line, then the description when the item has one. */
function linesIn(row: HTMLElement): Element[] {
  const name = within(row).getByTestId('library-choice-name');
  return Array.from(name.parentElement?.parentElement?.children ?? []);
}

/** `games_instance_content_add`'s reply for an item the game's rules could place. */
function addedReply(itemId: unknown) {
  return {
    status: 'added',
    itemId,
    layerId: `content:${String(itemId)}`,
    mountPath: 'Data',
    sourcePath: '',
    placementReason: null,
    thunderstore: null,
  };
}

/** The items added to the instance, in the order the add command was called for them. */
function addedIds(): string[] {
  return invokeMock.mock.calls
    .filter(([command]) => command === 'games_instance_content_add')
    .map(([, args]) => (args as { itemId: string }).itemId);
}

/** A refusal as the core sends one. */
function gamesError(code: string, message: string, details?: Record<string, unknown>) {
  return { code, message, details };
}

/** The last part of a picked path, as an import names the file it read. */
function pathName(path: unknown): string {
  return String(path).split('/').pop() ?? '';
}

/** `games_content_add`'s reply: a stored item, whether it was new or the library had it already. */
function storedReply(itemId: string, name: string, status: 'added' | 'existing') {
  return {
    status,
    item: {
      itemId,
      name,
      fileCount: 2,
      totalSize: 1024,
      sourceKind: 'archive',
      sourceLabel: `Archive: ${name}`,
      addedAtUnixMs: 1,
      gameIds: ['skyrim-se'],
    },
    objectsNew: status === 'added' ? 2 : 0,
    objectsRestored: status === 'existing' ? 2 : 0,
    skipped: [],
  };
}

/** The import and add commands in the order they were called. */
function importAndAddOrder(): string[] {
  return invokeMock.mock.calls
    .map(([command]) => command)
    .filter((command) => command === 'games_content_add' || command === 'games_instance_content_add');
}

describe('the "Add from your library" list', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    replies = {
      games_instance_content_list: () => ({ instanceId: 'inst-1', items: [] }),
      games_tools_list: () => ({ instanceId: 'inst-1', tools: [], known: [] }),
    };
    route();
  });

  it('offers this instance’s game and untied items only, sorted by name', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('m1', 'Sodium', ['minecraft']),
      libraryRow('s2', 'zEnhanced Camera', ['skyrim-se']),
      libraryRow('u1', 'My Textures'),
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('b1', 'Both Games', ['minecraft', 'skyrim-se']),
    );
    mountTab();
    await screen.findByLabelText('Search your library');
    expect(addChoiceNames()).toEqual(['alternate Start', 'Both Games', 'My Textures', 'zEnhanced Camera']);
  });

  it('shows no leak on the Minecraft side either: a game-only item stays out', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'SkyUI', ['skyrim-se']),
      libraryRow('m1', 'Sodium', ['minecraft']),
    );
    render(
      <ConfirmProvider>
        <TooltipProvider delayDuration={0}>
          <InstanceContentTab gameId="minecraft" instanceId="inst-1" />
        </TooltipProvider>
      </ConfirmProvider>,
    );
    await screen.findByLabelText('Search your library');
    expect(addChoiceNames()).toEqual(['Sodium']);
  });

  it('says the library has nothing for this game, not that it is empty or all added', async () => {
    replies.games_library_list = () => libraryReply(libraryRow('m1', 'Sodium', ['minecraft']));
    mountTab();
    expect(await screen.findByText(/Your library has nothing for this game yet/)).toBeInTheDocument();
    expect(screen.queryByLabelText('Search your library')).toBeNull();
    expect(screen.queryByText(/already in this instance/)).toBeNull();
  });

  it('draws its own background, so the game’s art does not show through the rows', async () => {
    replies.games_library_list = () => libraryReply(libraryRow('s1', 'SkyUI', ['skyrim-se']));
    mountTab();
    await screen.findByLabelText('Search your library');
    // The token the app's popovers and menus use (`components/ui/dropdown-menu.tsx`,
    // `select.tsx`): the box is opaque over whatever is behind it.
    expect(screen.getByRole('listbox', { name: PICKER })).toHaveClass('bg-popover');
  });

  it('narrows the list to what was typed, ignoring case', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'SkyUI', ['skyrim-se'], { sourceLabel: 'Archive: ui.7z' }),
      libraryRow('s2', 'Enhanced Camera', ['skyrim-se'], { sourceLabel: 'Archive: camera.7z' }),
      libraryRow('s3', 'Skyrim Sewers', ['skyrim-se'], { sourceLabel: 'Archive: sewers.7z' }),
    );
    mountTab();
    const search = await screen.findByLabelText('Search your library');
    fireEvent.change(search, { target: { value: 'SKY' } });
    expect(addChoiceNames()).toEqual(['Skyrim Sewers', 'SkyUI']);
  });

  it('still matches the version and the source, which the row no longer shows', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'SkyUI', ['skyrim-se'], { version: '6.2.1', sourceLabel: 'Archive: ui.7z' }),
      libraryRow('s2', 'Enhanced Camera', ['skyrim-se'], { version: '1.4.2', sourceLabel: 'Archive: camera.7z' }),
    );
    mountTab();
    const search = await screen.findByLabelText('Search your library');
    fireEvent.change(search, { target: { value: '1.4' } });
    expect(addChoiceNames()).toEqual(['Enhanced Camera']);
    fireEvent.change(search, { target: { value: 'camera.7z' } });
    expect(addChoiceNames()).toEqual(['Enhanced Camera']);
  });

  it('says nothing matches rather than showing an empty box', async () => {
    replies.games_library_list = () => libraryReply(libraryRow('s1', 'SkyUI', ['skyrim-se']));
    mountTab();
    const search = await screen.findByLabelText('Search your library');
    fireEvent.change(search, { target: { value: 'zzz' } });
    expect(screen.getByText('Nothing in your library matches “zzz”.')).toBeInTheDocument();
    expect(screen.queryByRole('listbox', { name: PICKER })).toBeNull();
  });

  it('shows an item’s saved description in place of the version, and no line when there is none', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'SkyUI', ['skyrim-se'], {
        description: 'The modern Skyrim interface, rebuilt from the ground up.',
        version: '6.2.1',
        sourceLabel: 'Archive: ui.7z',
      }),
      libraryRow('s2', 'Enhanced Camera', ['skyrim-se'], { version: '1.4.2' }),
    );
    mountTab();

    const withDescription = await screen.findByRole('option', { name: /^SkyUI/ });
    const line = within(withDescription).getByText('The modern Skyrim interface, rebuilt from the ground up.');
    // Muted, one line with an ellipsis, and the whole text on hover.
    expect(line).toHaveClass('text-muted-foreground', 'truncate');
    expect(line).toHaveAttribute('title', 'The modern Skyrim interface, rebuilt from the ground up.');
    // The old second line repeated the name: it is gone, and so are the version and the source.
    expect(within(withDescription).queryByText('6.2.1')).toBeNull();
    expect(within(withDescription).queryByText('Archive: ui.7z')).toBeNull();

    // No saved description means one line only: the name, and nothing pretending to be a second.
    const withoutDescription = screen.getByRole('option', { name: /^Enhanced Camera/ });
    expect(linesIn(withoutDescription).map((line) => line.textContent)).toEqual(['Enhanced Camera']);
    expect(withoutDescription).toHaveTextContent(/^Enhanced Camera$/);
  });

  it('keeps “Already added” on the row’s first line, beside the name', async () => {
    replies.games_instance_content_list = () => ({ instanceId: 'inst-1', items: [rowA] });
    replies.games_library_list = () => libraryReply(
      libraryRow('aaaa1111', 'Odin Patch', ['skyrim-se'], { description: null }),
      libraryRow('cccc3333', 'Sky Mod', ['skyrim-se'], { description: 'A bigger sky.' }),
    );
    mountTab();
    await screen.findByLabelText('Search your library');

    const added = await screen.findByRole('option', { name: /^Odin Patch/ });
    const badge = within(added).getByText('Already added');
    // The first line holds the name and the badge together; the row has no second line.
    expect(badge.parentElement).toBe(within(added).getByTestId('library-choice-name').parentElement);
    expect(linesIn(added)).toHaveLength(1);

    // A row that can still be added carries a description and no badge.
    const offered = screen.getByRole('option', { name: /^Sky Mod/ });
    expect(within(offered).queryByText('Already added')).toBeNull();
    expect(within(offered).getByText('A bigger sky.')).toBeInTheDocument();
  });

  it('opens a row’s card in the Library without choosing the row', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('s2', 'Better UI', ['skyrim-se']),
    );
    const onOpenLibrary = vi.fn();
    mountTab({ onOpenLibrary });
    await screen.findByLabelText('Search your library');

    const [firstView] = screen.getAllByRole('button', { name: 'View in library' });
    expect(screen.getAllByRole('button', { name: 'View in library' })).toHaveLength(2);
    fireEvent.click(firstView);

    // It asks the shell for this item's card, and only that: the row is still not chosen, so Add
    // has nothing to add.
    expect(onOpenLibrary).toHaveBeenCalledWith('s1');
    expect(onOpenLibrary).toHaveBeenCalledTimes(1);
    expect(addChoices().map((row) => row.getAttribute('aria-selected'))).toEqual(['false', 'false']);
    expect(screen.getByRole('button', { name: 'Add to instance' })).toBeDisabled();
  });

  it('draws a row’s box filled and ticked while the row is chosen, and empty once it is not', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('s2', 'Better UI', ['skyrim-se']),
    );
    mountTab();
    await screen.findByLabelText('Search your library');

    const [first, second] = addChoices();
    // Nothing is chosen: an outline, and no tick drawn at all.
    for (const row of [first, second]) {
      expect(row).toHaveAttribute('aria-selected', 'false');
      expect(boxIn(row)).not.toHaveClass('bg-primary');
      expect(boxIn(row).querySelector('svg')).toBeNull();
    }

    // Choosing the row fills its box: the theme's primary as the fill, and its foreground for
    // the tick. Never the row's own accent text, which in the light theme sits one shade from
    // `--primary` — a tick painted in it would vanish into the box.
    fireEvent.click(first);
    expect(first).toHaveAttribute('aria-selected', 'true');
    expect(boxIn(first)).toHaveClass('bg-primary', 'text-primary-foreground');
    expect(boxIn(first).querySelector('svg')).not.toBeNull();
    // And only that row's box: the other row is still an empty outline.
    expect(boxIn(second).querySelector('svg')).toBeNull();

    // The box is part of the row, so a click on it chooses the row, as a click anywhere else does.
    fireEvent.click(boxIn(second));
    expect(second).toHaveAttribute('aria-selected', 'true');
    expect(boxIn(second).querySelector('svg')).not.toBeNull();
    expect(screen.getByRole('button', { name: 'Add 2 to instance' })).toBeEnabled();

    fireEvent.click(boxIn(first));
    expect(first).toHaveAttribute('aria-selected', 'false');
    expect(boxIn(first).querySelector('svg')).toBeNull();
    expect(screen.getByRole('button', { name: 'Add to instance' })).toBeEnabled();
  });

  it('moves the cursor with the arrow keys, toggles with Space, and adds with Enter', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('s2', 'Better UI', ['skyrim-se']),
    );
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    const search = await screen.findByLabelText('Search your library');
    expect(addChoices().map((row) => row.getAttribute('aria-selected'))).toEqual(['false', 'false']);

    // Before the arrows are used, a space is a space: the search box is a text field.
    fireEvent.keyDown(search, { key: ' ' });
    expect(addChoices().map((row) => row.getAttribute('aria-selected'))).toEqual(['false', 'false']);

    fireEvent.keyDown(search, { key: 'ArrowDown' });
    expect(addChoices()[0]).toHaveAttribute('data-cursor', 'true');
    fireEvent.keyDown(search, { key: ' ' });
    expect(addChoices()[0]).toHaveAttribute('aria-selected', 'true');
    fireEvent.keyDown(search, { key: 'ArrowDown' });
    expect(addChoices()[1]).toHaveAttribute('data-cursor', 'true');
    fireEvent.keyDown(search, { key: 'ArrowUp' });
    expect(addChoices()[0]).toHaveAttribute('data-cursor', 'true');

    fireEvent.keyDown(search, { key: 'Enter' });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith('games_instance_content_add', {
      instanceId: 'inst-1',
      itemId: 's1',
    }));
  });

  it('wraps round the rows with the arrow keys instead of stopping at the end', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('s2', 'Better UI', ['skyrim-se']),
    );
    mountTab();
    const search = await screen.findByLabelText('Search your library');
    fireEvent.keyDown(search, { key: 'ArrowUp' });
    expect(addChoices()[1]).toHaveAttribute('data-cursor', 'true');
    fireEvent.keyDown(search, { key: 'ArrowDown' });
    expect(addChoices()[0]).toHaveAttribute('data-cursor', 'true');
  });

  it('forgets a selection the new search text hides, so Add cannot add an unseen item', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'SkyUI', ['skyrim-se']),
      libraryRow('s2', 'Enhanced Camera', ['skyrim-se']),
    );
    mountTab();
    const search = await screen.findByLabelText('Search your library');
    fireEvent.click(await screen.findByRole('option', { name: /^SkyUI/ }));
    expect(screen.getByRole('button', { name: 'Add to instance' })).toBeEnabled();
    fireEvent.change(search, { target: { value: 'camera' } });
    expect(screen.getByRole('button', { name: 'Add to instance' })).toBeDisabled();
  });

  it('adds every chosen row in the order shown, and says once what it did', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('s2', 'Better UI', ['skyrim-se']),
    );
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByLabelText('Search your library');

    fireEvent.click(screen.getByRole('option', { name: /^alternate Start/ }));
    fireEvent.click(screen.getByRole('option', { name: /^Better UI/ }));
    expect(addChoices().map((row) => row.getAttribute('aria-selected'))).toEqual(['true', 'true']);

    fireEvent.click(screen.getByRole('button', { name: 'Add 2 to instance' }));

    expect(await screen.findByText('Added 2.')).toBeInTheDocument();
    expect(addedIds()).toEqual(['s1', 's2']);
  });

  it('keeps the single item’s own line when only one row is chosen', async () => {
    replies.games_library_list = () => libraryReply(libraryRow('s1', 'alternate Start', ['skyrim-se']));
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByLabelText('Search your library');
    fireEvent.click(screen.getByRole('option', { name: /^alternate Start/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Add to instance' }));
    expect(await screen.findByText('Added alternate Start.')).toBeInTheDocument();
  });

  it('opens the installer in the middle of the queue and carries on once it is closed', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('f2', 'Enhanced Installer', ['skyrim-se']),
      libraryRow('s3', 'SkyUI', ['skyrim-se']),
    );
    replies.games_instance_content_add = (args) => (args.itemId === 'f2'
      ? { status: 'needs_installer', itemId: 'f2', reason: 'it has a fomod installer', topLevel: ['fomod'] }
      : addedReply(args.itemId));
    replies.games_fomod_show = () => ({
      installer: {
        itemId: 'f2',
        title: 'Sky Installer',
        author: null,
        version: null,
        description: null,
        requires: null,
        alwaysInstalledCount: 0,
        conditionalInstallCount: 0,
        steps: [],
      },
      suggestedChoices: [],
    });
    mountTab();
    await screen.findByLabelText('Search your library');
    for (const name of [/^alternate Start/, /^Enhanced Installer/, /^SkyUI/]) {
      fireEvent.click(screen.getByRole('option', { name }));
    }

    fireEvent.click(screen.getByRole('button', { name: 'Add 3 to instance' }));

    const wizard = await screen.findByTestId('fomod-wizard');
    // The queue stopped at the installer's questions: the item after it has not been added yet.
    expect(addedIds()).toEqual(['s1', 'f2']);

    fireEvent.click(within(wizard).getByRole('button', { name: 'Close' }));

    await waitFor(() => expect(addedIds()).toEqual(['s1', 'f2', 's3']));
    expect(await screen.findByText('Added 2. 1 needs its installer answered.')).toBeInTheDocument();
  });

  it('selects all of the rows the search leaves, and Clear drops them', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'SkyUI', ['skyrim-se'], { sourceLabel: 'Archive: ui.7z' }),
      libraryRow('s2', 'Enhanced Camera', ['skyrim-se'], { sourceLabel: 'Archive: camera.7z' }),
      libraryRow('s3', 'Skyrim Sewers', ['skyrim-se'], { sourceLabel: 'Archive: sewers.7z' }),
    );
    mountTab();
    const search = await screen.findByLabelText('Search your library');
    fireEvent.change(search, { target: { value: 'sky' } });

    fireEvent.click(screen.getByRole('button', { name: 'Select all shown' }));

    expect(addChoiceNames()).toEqual(['Skyrim Sewers', 'SkyUI']);
    expect(addChoices().map((row) => row.getAttribute('aria-selected'))).toEqual(['true', 'true']);
    expect(screen.getByRole('button', { name: 'Add 2 to instance' })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Clear' }));
    expect(addChoices().map((row) => row.getAttribute('aria-selected'))).toEqual(['false', 'false']);
    expect(screen.getByRole('button', { name: 'Add to instance' })).toBeDisabled();
  });

  it('names the item that failed and adds the rest', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('s2', 'Broken Mod', ['skyrim-se']),
      libraryRow('s3', 'SkyUI', ['skyrim-se']),
    );
    replies.games_instance_content_add = (args) => {
      if (args.itemId === 's2') throw new Error('the archive could not be read');
      return addedReply(args.itemId);
    };
    mountTab();
    await screen.findByLabelText('Search your library');
    for (const name of [/^alternate Start/, /^Broken Mod/, /^SkyUI/]) {
      fireEvent.click(screen.getByRole('option', { name }));
    }
    fireEvent.click(screen.getByRole('button', { name: 'Add 3 to instance' }));

    expect(await screen.findByText('Added 2. 1 failed: Broken Mod: the archive could not be read.'))
      .toBeInTheDocument();
    expect(addedIds()).toEqual(['s1', 's2', 's3']);
  });

  it('shows the placement note for the item that needs it and then carries on', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('u1', 'Loose Files', ['skyrim-se']),
    );
    replies.games_instance_content_add = (args) => {
      if (args.itemId === 'u1') {
        throw gamesError('placement_unknown', 'nothing says where Loose.esp goes', {
          topLevel: ['Loose.esp'],
          note: 'The archive has no Data folder and no plugin file.',
        });
      }
      return addedReply(args.itemId);
    };
    mountTab();
    await screen.findByLabelText('Search your library');
    fireEvent.click(screen.getByRole('option', { name: /^alternate Start/ }));
    fireEvent.click(screen.getByRole('option', { name: /^Loose Files/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Add 2 to instance' }));

    const dialog = await screen.findByTestId('placement-unknown');
    expect(dialog).toHaveTextContent('The archive has no Data folder and no plugin file.');
    // The note's own Close button, not the dialog's X: either one lets the queue carry on.
    fireEvent.click(within(dialog).getAllByRole('button', { name: 'Close' })[0]);

    expect(await screen.findByText(
      'Added 1. 1 failed: Loose Files: The archive has no Data folder and no plugin file.',
    )).toBeInTheDocument();
  });
});

describe('InstanceContentTab', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    replies = {
      games_instance_content_list: () => ({ instanceId: 'inst-1', items: [rowA, rowB] }),
      games_library_list: () => libraryReply(storeOther),
      games_tools_list: () => ({ instanceId: 'inst-1', tools: [], known: [] }),
    };
    route();
  });

  it('lists the content in load order, with where each item came from and where it goes', async () => {
    mountTab();
    const rows = await screen.findAllByTestId('instance-content-row');
    expect(rows).toHaveLength(2);
    expect(within(rows[0]).getByText('Odin Patch')).toBeInTheDocument();
    expect(within(rows[0]).getByText('Archive: odin.zip')).toBeInTheDocument();
    expect(within(rows[0]).getByText('Installs into the Data folder')).toBeInTheDocument();
    expect(within(rows[1]).getAllByText('Disabled').length).toBeGreaterThan(0);
    expect(within(rows[1]).getByText('Installs textures into the game folder')).toBeInTheDocument();
  });

  it('moves an item one place toward the top of the load order when asked to move it up', async () => {
    mountTab();
    await screen.findAllByTestId('instance-content-row');
    replies.games_instance_content_move = () => null;
    fireEvent.click(screen.getByRole('button', { name: 'Move Texture Pack up' }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith('games_instance_content_move', {
      instanceId: 'inst-1',
      itemId: 'bbbb2222',
      position: 1,
    }));
  });

  it('uses the shared content panel with only the columns and wording a game can fill', async () => {
    mountTab();
    await screen.findAllByTestId('instance-content-row');

    expect(screen.getByRole('heading', { name: 'Content (2)' })).toBeInTheDocument();
    expect(screen.queryByText('Installed Mods')).toBeNull();
    expect(screen.queryByText('Modrinth downloads')).toBeNull();
    expect(screen.queryByText('Loader mod ID')).toBeNull();
    expect(screen.queryByLabelText('Curation filter')).toBeNull();
    expect(screen.queryByLabelText('Group installed content')).toBeNull();
    expect(screen.queryByText(/Group: Modpack/)).toBeNull();
    expect(screen.getAllByTestId('load-order-number').map((element) => element.textContent)).toEqual(['1.', '2.']);
    expect(screen.getByRole('button', { name: 'Move Texture Pack up' })).toBeInTheDocument();
  });

  it('shows a failed reorder’s error and leaves the list in its true order', async () => {
    mountTab();
    await screen.findAllByTestId('instance-content-row');
    replies.games_instance_content_move = () => Promise.reject({
      code: 'core_failed',
      message: 'Layer file is damaged.',
    });

    fireEvent.click(screen.getByRole('button', { name: 'Move Texture Pack up' }));

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('Could not move Texture Pack. Layer file is damaged.');
    const rows = screen.getAllByTestId('instance-content-row');
    expect(rows[0]).toHaveTextContent('Odin Patch');
    expect(rows[1]).toHaveTextContent('Texture Pack');
    expect(screen.getAllByTestId('load-order-number').map((element) => element.textContent)).toEqual(['1.', '2.']);
  });

  it('shows an empty state with a next step when the instance has no content', async () => {
    replies.games_instance_content_list = () => ({ instanceId: 'inst-1', items: [] });
    mountTab();
    expect(await screen.findByText(/This instance has no content yet/)).toBeInTheDocument();
    expect(screen.queryByTestId('instance-content-row')).toBeNull();
  });

  it('says why the content cannot be read, rather than showing an empty tab', async () => {
    replies.games_instance_content_list = () => Promise.reject({
      code: 'core_failed',
      message: 'Layer file is damaged.',
    });
    mountTab();
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('Layer file is damaged.');
    expect(screen.queryByText(/This instance has no content yet/)).toBeNull();
  });

  it('offers only library items the instance does not already have', async () => {
    mountTab();
    await screen.findAllByTestId('instance-content-row');
    expect(addChoiceNames()).toEqual(['Sky Mod']);
  });

  it('shows a library item this instance already has, muted and not selectable', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('aaaa1111', 'Odin Patch', ['skyrim-se']),
      libraryRow('cccc3333', 'Sky Mod', ['skyrim-se']),
    );
    mountTab();
    await screen.findAllByTestId('instance-content-row');
    const added = await screen.findByRole('option', { name: /^Odin Patch/ });
    expect(added).toHaveTextContent('Already added');
    expect(added).toBeDisabled();
    expect(added).toHaveAttribute('aria-selected', 'false');
    fireEvent.click(added);
    expect(screen.getByRole('button', { name: 'Add to instance' })).toBeDisabled();
    expect(screen.getByRole('option', { name: /^Sky Mod/ })).toBeEnabled();
  });

  it('shows the note under the Unknown placement prompt when a rule could not be judged', async () => {
    replies.games_instance_content_add = () => Promise.reject({
      code: 'placement_unknown',
      message: 'Agora cannot tell where these files go.',
      details: { topLevel: ['Data'], note: 'A rule could not be judged.' },
    });
    mountTab();
    await screen.findAllByTestId('instance-content-row');
    fireEvent.click(await screen.findByRole('option', { name: /^Sky Mod/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Add to instance' }));
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent('Agora cannot tell where these files go');
    expect(dialog).toHaveTextContent('Top-level entries: Data');
    expect(within(dialog).getByText('A rule could not be judged.')).toHaveClass('text-muted-foreground');
  });

  it('runs an item-scoped tool from the content row’s menu, after its inputs are filled in', async () => {
    const tool = {
      toolId: 'patcher',
      name: 'Patcher',
      declared: true,
      current: null,
      previous: null,
      status: null,
      conflicts: false,
      outputKind: 'generated_layer',
      outputFolder: null,
      installed: true,
      exe: 'Data/patcher.exe',
      fromMod: 'Patcher mod',
      runOnly: true,
      scope: 'item',
      inputs: [{ id: 'profile', label: 'Profile', kind: 'text', required: true, default: null, choices: [], arg: '--profile' }],
      inputValues: {},
    };
    replies.games_tools_list = () => ({ instanceId: 'inst-1', tools: [tool], known: ['Patcher'] });
    replies.games_tools_save_inputs = () => null;
    replies.games_tools_run = () => ({
      status: 'finished',
      outcome: {
        toolId: 'patcher', name: 'Patcher', run: 'run-1', capture: 'links', captureReason: null,
        promoted: true, current: '1', previous: null, written: [], deleted: [], exitCode: 0,
        cancelled: false, failedFolder: null, failure: null, copiedLayer: null,
        installChanges: { created: [], changed: [], deleted: [], mayBeIncomplete: false, unavailable: null },
        swap: null, offers: [], unchangedDropped: 0,
      },
    });
    mountTab();
    await screen.findAllByTestId('instance-content-row');
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith('games_tools_list', { instanceId: 'inst-1' }));
    const user = userEvent.setup();
    await user.click(screen.getByRole('button', { name: 'More actions for Odin Patch' }));
    await user.click(await screen.findByRole('menuitem', { name: /Run Patcher on this/ }));
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent('Run Patcher on Odin Patch');
    fireEvent.change(within(dialog).getByLabelText('Profile (required)'), { target: { value: 'main' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Run Patcher' }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith('games_tools_run', {
      instanceId: 'inst-1',
      toolId: 'patcher',
      capture: 'auto',
      refusal: null,
      confirmSwap: false,
      itemId: 'aaaa1111',
    }));
    expect(await screen.findByText('Ran Patcher on Odin Patch.')).toBeInTheDocument();
  });

  it('opens the installer when an added archive needs one, rather than adding it silently', async () => {
    replies.games_instance_content_add = () => ({
      status: 'needs_installer',
      itemId: 'cccc3333',
      reason: 'it has a fomod installer',
      topLevel: ['fomod'],
    });
    replies.games_fomod_show = () => ({
      installer: {
        itemId: 'cccc3333',
        title: 'Sky Installer',
        author: null,
        version: null,
        description: null,
        requires: null,
        alwaysInstalledCount: 0,
        conditionalInstallCount: 0,
        steps: [],
      },
      suggestedChoices: [],
    });
    mountTab();
    await screen.findAllByTestId('instance-content-row');
    fireEvent.click(await screen.findByRole('option', { name: /^Sky Mod/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Add to instance' }));
    expect(await screen.findByTestId('fomod-wizard')).toBeInTheDocument();
    expect(invokeMock).toHaveBeenCalledWith('games_instance_content_add', {
      instanceId: 'inst-1',
      itemId: 'cccc3333',
    });
  });
});

describe('importing mods on the Content tab', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    replies = {
      games_instance_content_list: () => ({ instanceId: 'inst-1', items: [] }),
      games_library_list: () => libraryReply(),
      games_tools_list: () => ({ instanceId: 'inst-1', tools: [], known: [] }),
    };
    route();
  });

  it('imports each picked archive and then adds them one at a time', async () => {
    replies.pick_open_files = () => ['/mods/Odin.zip', '/mods/SkyUI.7z'];
    replies.games_content_add = (args) => storedReply(pathName(args.sourcePath), pathName(args.sourcePath), 'added');
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByRole('button', { name: 'Import mods…' });

    fireEvent.click(screen.getByRole('button', { name: 'Import mods…' }));

    expect(await screen.findByText('Added 2.')).toBeInTheDocument();
    expect(importAndAddOrder()).toEqual([
      'games_content_add',
      'games_content_add',
      'games_instance_content_add',
      'games_instance_content_add',
    ]);
    expect(addedIds()).toEqual(['Odin.zip', 'SkyUI.7z']);
  });

  it('adds the library’s own copy instead of importing a file it already has', async () => {
    replies.pick_open_files = () => ['/mods/Odin.zip'];
    replies.games_content_add = () => storedReply('odin1111', 'Odin Patch', 'existing');
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByRole('button', { name: 'Import mods…' });

    fireEvent.click(screen.getByRole('button', { name: 'Import mods…' }));

    expect(await screen.findByText('Added 1. Odin Patch was already in your library.')).toBeInTheDocument();
    expect(invokeMock.mock.calls.filter(([command]) => command === 'games_content_add')).toHaveLength(1);
    expect(addedIds()).toEqual(['odin1111']);
  });

  it('does nothing when the picker is cancelled', async () => {
    replies.pick_open_files = () => [];
    mountTab();
    await screen.findByRole('button', { name: 'Import mods…' });

    fireEvent.click(screen.getByRole('button', { name: 'Import mods…' }));

    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith('pick_open_files', expect.anything()));
    expect(invokeMock.mock.calls.filter(([command]) => command === 'games_content_add')).toHaveLength(0);
    expect(screen.queryByRole('status')).toBeNull();
  });

  it('imports a folder through the same path', async () => {
    replies.pick_directory = () => '/mods/SkyUI';
    replies.games_content_add = () => storedReply('skyui999', 'SkyUI', 'added');
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByText('Import adds the files to your library and to this instance.');

    fireEvent.click(screen.getByRole('button', { name: 'Import a folder…' }));

    expect(await screen.findByText('Added 1.')).toBeInTheDocument();
    expect(invokeMock).toHaveBeenCalledWith('games_content_add', {
      sourcePath: '/mods/SkyUI',
      name: null,
      gameId: 'skyrim-se',
      withoutUnwritableNames: false,
    });
    expect(addedIds()).toEqual(['skyui999']);
  });

  it('names a file the import could not read and imports the rest', async () => {
    replies.pick_open_files = () => ['/mods/Odin.zip', '/mods/Broken.rar'];
    replies.games_content_add = (args) => {
      if (pathName(args.sourcePath) === 'Broken.rar') throw new Error('the archive could not be read');
      return storedReply(pathName(args.sourcePath), pathName(args.sourcePath), 'added');
    };
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByRole('button', { name: 'Import mods…' });

    fireEvent.click(screen.getByRole('button', { name: 'Import mods…' }));

    expect(await screen.findByText('Added 1. 1 failed: Broken.rar: the archive could not be read.'))
      .toBeInTheDocument();
    expect(addedIds()).toEqual(['Odin.zip']);
  });
});

describe('importing a file whose names this disk cannot hold', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    replies = {
      games_instance_content_list: () => ({ instanceId: 'inst-1', items: [] }),
      games_library_list: () => libraryReply(),
      games_tools_list: () => ({ instanceId: 'inst-1', tools: [], known: [] }),
    };
    route();
  });

  it('asks the Library page’s question, and imports the rest when the person says so', async () => {
    replies.pick_open_files = () => ['/mods/odin.zip'];
    let attempts = 0;
    replies.games_content_add = (args) => {
      attempts += 1;
      if (!args.withoutUnwritableNames) {
        throw gamesError(
          'UNWRITABLE_NAMES',
          "'odin.zip' has 1 entry a disk cannot hold, so nothing was imported:\n  'Data/con.txt'",
          { entries: [{ name: 'Data/con.txt', reason: "component 'con.txt' uses Windows device name 'con'" }] },
        );
      }
      return storedReply('odin1111', 'odin.zip', 'added');
    };
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByRole('button', { name: 'Import mods…' });

    fireEvent.click(screen.getByRole('button', { name: 'Import mods…' }));

    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent('Add this archive without the files Windows cannot name?');
    expect(dialog).toHaveTextContent('Data/con.txt');
    expect(within(dialog).getByRole('button', { name: 'Add without them' })).toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Add without them' }));

    expect(await screen.findByText('Added 1.')).toBeInTheDocument();
    expect(attempts).toBe(2);
    expect(invokeMock).toHaveBeenCalledWith('games_content_add', {
      sourcePath: '/mods/odin.zip',
      name: null,
      gameId: 'skyrim-se',
      withoutUnwritableNames: true,
    });
    expect(addedIds()).toEqual(['odin1111']);
  });

  it('names the file it left out when the person says no, and imports the others', async () => {
    replies.pick_open_files = () => ['/mods/odin.zip', '/mods/SkyUI.7z'];
    replies.games_content_add = (args) => {
      if (pathName(args.sourcePath) === 'odin.zip' && !args.withoutUnwritableNames) {
        throw gamesError('UNWRITABLE_NAMES', "'odin.zip' has 1 entry a disk cannot hold", {
          entries: [{ name: 'Data/con.txt', reason: 'a Windows device name' }],
        });
      }
      return storedReply(pathName(args.sourcePath), pathName(args.sourcePath), 'added');
    };
    replies.games_instance_content_add = (args) => addedReply(args.itemId);
    mountTab();
    await screen.findByRole('button', { name: 'Import mods…' });

    fireEvent.click(screen.getByRole('button', { name: 'Import mods…' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));

    expect(await screen.findByText(
      'Added 1. 1 failed: odin.zip: \'odin.zip\' has 1 entry a disk cannot hold.',
    )).toBeInTheDocument();
    expect(addedIds()).toEqual(['SkyUI.7z']);
  });
});

describe('an item this instance already has', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    replies = {
      games_instance_content_list: () => ({ instanceId: 'inst-1', items: [] }),
      games_library_list: () => libraryReply(),
      games_tools_list: () => ({ instanceId: 'inst-1', tools: [], known: [] }),
    };
    route();
  });

  it('is named as already here instead of failing when an import brings it back', async () => {
    replies.games_instance_content_list = () => ({ instanceId: 'inst-1', items: [rowA] });
    replies.pick_open_files = () => ['/mods/Odin.zip'];
    replies.games_content_add = () => storedReply('aaaa1111', 'Odin Patch', 'existing');
    mountTab();
    await screen.findByRole('button', { name: 'Import mods…' });

    fireEvent.click(screen.getByRole('button', { name: 'Import mods…' }));

    // Both halves are true and both are named: the library had the file, and the instance has it.
    expect(await screen.findByText(
      'Odin Patch was already in your library. Odin Patch is already in this instance.',
    )).toBeInTheDocument();
    expect(addedIds()).toEqual([]);
  });

  it('is named as already here when the add command says so, not as a failure', async () => {
    replies.games_library_list = () => libraryReply(
      libraryRow('s1', 'alternate Start', ['skyrim-se']),
      libraryRow('s2', 'Better UI', ['skyrim-se']),
    );
    replies.games_instance_content_add = (args) => {
      if (args.itemId === 's1') throw gamesError('content_already_present', "content item 's1' is already present in instance");
      return addedReply(args.itemId);
    };
    mountTab();
    await screen.findByLabelText('Search your library');
    fireEvent.click(screen.getByRole('option', { name: /^alternate Start/ }));
    fireEvent.click(screen.getByRole('option', { name: /^Better UI/ }));
    fireEvent.click(screen.getByRole('button', { name: 'Add 2 to instance' }));

    expect(await screen.findByText('Added 1. alternate Start is already in this instance.'))
      .toBeInTheDocument();
  });
});
