/**
 * Opening a named Settings section from elsewhere in the app (the command
 * palette, and a game's pages that send players to its installs, bases or
 * recovery).
 *
 * Settings remembers its top-level tab, not its sub-page, and it only reads
 * what it remembers when it mounts. A request is therefore held here until the
 * next Settings mount takes it, and also announced to a Settings that is
 * already open, which takes it on the event.
 */

export interface SettingsSectionTarget {
  /** Settings tab id, e.g. `appearance`. */
  tab: string;
  /** Sub-page id inside that tab, e.g. `interface`. */
  page: string;
}

export const SETTINGS_SECTION_EVENT = 'agora-settings-section';

let pending: SettingsSectionTarget | null = null;

export function requestSettingsSection(target: SettingsSectionTarget): void {
  pending = target;
  window.dispatchEvent(new CustomEvent(SETTINGS_SECTION_EVENT));
}

/**
 * Open Settings at `target`, from any page. The shell listens for `agora-navigate` and opens
 * Settings, which then takes the held request.
 */
export function openSettingsSection(target: SettingsSectionTarget): void {
  requestSettingsSection(target);
  window.dispatchEvent(new CustomEvent('agora-navigate', { detail: 'settings' }));
}

/** The pages of the selected game's own Settings section (rail id `game`). */
export type GameSettingsPage = 'new-instances' | 'installs' | 'bases' | 'recovery';

/** Open one page of the selected game's Settings section. */
export function openGameSettings(page: GameSettingsPage): void {
  openSettingsSection({ tab: 'game', page });
}

/** Read the held request without consuming it (a mount's first render). */
export function peekPendingSettingsSection(): SettingsSectionTarget | null {
  return pending;
}

/** Consume the held request, so one request opens one section once. */
export function takePendingSettingsSection(): SettingsSectionTarget | null {
  const target = pending;
  pending = null;
  return target;
}

export interface SettingsSectionEntry {
  label: string;
  icon: string;
  /** Other words that find this entry, besides its label. */
  keywords: string[];
  target: SettingsSectionTarget;
}

/** Settings sections the command palette can open directly. */
export const SETTINGS_SECTION_ENTRIES: SettingsSectionEntry[] = [
  {
    label: 'Appearance',
    icon: '🎨',
    keywords: ['theme', 'colour', 'color', 'dark mode', 'light mode'],
    target: { tab: 'appearance', page: 'theme' },
  },
  {
    label: 'Text size',
    icon: '🔠',
    keywords: ['text scale', 'font size', 'font', 'zoom', 'larger text'],
    target: { tab: 'appearance', page: 'interface' },
  },
  {
    label: 'Game support',
    icon: '🎮',
    // Other games arrive as official game plugins from the More games card, which lives here.
    keywords: ['more games', 'add a game', 'other games', 'game plugin', 'skyrim', 'creation engine', 'steam'],
    target: { tab: 'general', page: 'games' },
  },
  {
    label: 'Plugins',
    icon: '🧩',
    keywords: ['plugin manager', 'add-on', 'addon', 'extension'],
    target: { tab: 'services', page: 'plugins' },
  },
];

/**
 * The selected game's own Settings pages (rail id `game`), for the palette. Only for a game other
 * than Minecraft: with Minecraft selected that section has no pages. `gameName` is the short name
 * the Settings rail shows, so an entry reads like the place it opens.
 */
export function gameSettingsEntries(gameName: string): SettingsSectionEntry[] {
  const page = (
    label: string,
    icon: string,
    keywords: string[],
    id: GameSettingsPage,
  ): SettingsSectionEntry => ({
    label: `${gameName} settings: ${label}`,
    icon,
    keywords: [gameName, ...keywords],
    target: { tab: 'game', page: id },
  });
  return [
    page('Instances', '📦', ['new instances', 'create', 'defaults', 'recently deleted'], 'new-instances'),
    page('Installs', '📁', ['install', 'game folder', 'steam', 'gog', 'add a game folder'], 'installs'),
    page('Bases', '🧱', ['base', 'pinned', 'build a base'], 'bases'),
    page('Recovery', '🛟', ['recover', 'repair', 'restore', 'backup'], 'recovery'),
  ];
}

/**
 * Entries whose label or keywords contain the query. An empty query finds all. `gameName`
 * adds the selected game's own pages (see `gameSettingsEntries`).
 */
export function matchSettingsSections(query: string, gameName?: string | null): SettingsSectionEntry[] {
  const entries = gameName
    ? [...SETTINGS_SECTION_ENTRIES, ...gameSettingsEntries(gameName)]
    : SETTINGS_SECTION_ENTRIES;
  const needle = query.trim().replace(/\s+/g, ' ').toLowerCase();
  if (!needle) return [...entries];
  return entries.filter((entry) =>
    [entry.label, ...entry.keywords].some((word) => word.toLowerCase().includes(needle)),
  );
}
