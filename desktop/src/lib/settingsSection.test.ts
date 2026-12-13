import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  SETTINGS_SECTION_EVENT,
  matchSettingsSections,
  peekPendingSettingsSection,
  requestSettingsSection,
  takePendingSettingsSection,
} from './settingsSection';

afterEach(() => {
  // Drop any request a test left behind.
  takePendingSettingsSection();
});

const labels = (query: string) => matchSettingsSections(query).map((entry) => entry.label);

describe('matchSettingsSections', () => {
  it('finds Appearance and Text size by their labels', () => {
    expect(labels('Appearance')).toEqual(['Appearance']);
    expect(labels('text size')).toEqual(['Text size']);
  });

  it('finds Text size by the words people use for it', () => {
    expect(labels('text scale')).toEqual(['Text size']);
    expect(labels('font size')).toEqual(['Text size']);
  });

  it('ignores case, and surrounding or stray whitespace', () => {
    expect(labels('TEXT SIZE')).toEqual(['Text size']);
    expect(labels('  text   scale  ')).toEqual(['Text size']);
    expect(labels('  Appearance  ')).toEqual(['Appearance']);
  });

  it('an empty or whitespace-only query finds every section', () => {
    expect(labels('')).toEqual(['Appearance', 'Text size', 'Game support', 'Plugins']);
    expect(labels('   ')).toEqual(['Appearance', 'Text size', 'Game support', 'Plugins']);
  });

  it('finds plugins, and where other games are added, by the words people try', () => {
    expect(labels('plugin')).toEqual(['Game support', 'Plugins']);
    expect(labels('skyrim')).toEqual(['Game support']);
    expect(labels('more games')).toEqual(['Game support']);
  });

  it('finds nothing for a query that matches no section', () => {
    expect(labels('zzz-no-such-setting')).toEqual([]);
  });

  it("adds the selected game's own Settings pages, found by the game or the page", () => {
    const forGame = (query: string) => matchSettingsSections(query, 'Skyrim SE').map((entry) => entry.label);
    expect(forGame('Skyrim')).toEqual([
      'Game support',
      'Skyrim SE settings: Instances',
      'Skyrim SE settings: Installs',
      'Skyrim SE settings: Bases',
      'Skyrim SE settings: Recovery',
    ]);
    expect(forGame('bases')).toEqual(['Skyrim SE settings: Bases']);
    expect(forGame('repair')).toEqual(['Skyrim SE settings: Recovery']);
    expect(matchSettingsSections('', 'Skyrim SE').slice(4).map((entry) => entry.target)).toEqual([
      { tab: 'game', page: 'new-instances' },
      { tab: 'game', page: 'installs' },
      { tab: 'game', page: 'bases' },
      { tab: 'game', page: 'recovery' },
    ]);
    // Minecraft has no pages there, so none are offered without a game.
    expect(labels('bases')).toEqual([]);
  });

  it('each section opens a real Settings tab and page', () => {
    const targets = matchSettingsSections('').map((entry) => entry.target);
    expect(targets).toEqual([
      { tab: 'appearance', page: 'theme' },
      { tab: 'appearance', page: 'interface' },
      { tab: 'general', page: 'games' },
      { tab: 'services', page: 'plugins' },
    ]);
  });
});

describe('pending Settings section request', () => {
  it('peek reads the request without consuming it', () => {
    requestSettingsSection({ tab: 'appearance', page: 'interface' });
    expect(peekPendingSettingsSection()).toEqual({ tab: 'appearance', page: 'interface' });
    expect(peekPendingSettingsSection()).toEqual({ tab: 'appearance', page: 'interface' });
  });

  it('take consumes the request, so it opens one section once', () => {
    requestSettingsSection({ tab: 'appearance', page: 'interface' });
    expect(takePendingSettingsSection()).toEqual({ tab: 'appearance', page: 'interface' });
    expect(takePendingSettingsSection()).toBeNull();
    expect(peekPendingSettingsSection()).toBeNull();
  });

  it('a later request replaces an unconsumed one', () => {
    requestSettingsSection({ tab: 'appearance', page: 'theme' });
    requestSettingsSection({ tab: 'appearance', page: 'interface' });
    expect(takePendingSettingsSection()).toEqual({ tab: 'appearance', page: 'interface' });
  });

  it('taking with nothing requested returns null', () => {
    expect(takePendingSettingsSection()).toBeNull();
  });

  it('announces the request to an open Settings', () => {
    const listener = vi.fn();
    window.addEventListener(SETTINGS_SECTION_EVENT, listener);
    try {
      requestSettingsSection({ tab: 'appearance', page: 'interface' });
      expect(listener).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener(SETTINGS_SECTION_EVENT, listener);
    }
  });
});
