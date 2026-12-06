/**
 * The one line for the last launch through `agora games wrap`. It must never claim the mods were
 * shown when they were not: the view, a step down, a launch the wrapper left untouched, and one
 * that has not ended are four different sentences.
 */
import { describe, expect, it } from 'vitest';
import { lastLaunchLine } from './lastLaunch';
import type { LastWrapInfo } from './api';

function info(overrides: Partial<LastWrapInfo> = {}): LastWrapInfo {
  return {
    supported: true,
    at: '2026-12-03T19:20:00Z',
    startedOnly: false,
    modsApplied: true,
    mechanism: 'kernel overlayfs with userxattr',
    note: null,
    entry: 'entry text',
    ...overrides,
  };
}

describe('lastLaunchLine', () => {
  it('says the launch ran with the mods through the view', () => {
    expect(lastLaunchLine(info())).toBe('Last launch: with your mods (Linux view).');
  });

  it('says the launch ran without the mods, and why', () => {
    expect(
      lastLaunchLine(
        info({
          modsApplied: false,
          mechanism: 'untouched',
          note: 'no pending launch and no default instance for this game',
        }),
      ),
    ).toBe('Last launch: without your mods: no pending launch and no default instance for this game.');
  });

  it('says a run that has not ended has not ended, and where to read more', () => {
    const line = lastLaunchLine(
      info({ startedOnly: true, modsApplied: false, mechanism: '', note: null }),
    );
    expect(line).toMatch(
      /^Last launch: started .+, still running or stopped before Agora could record how it ended\. See the wrap log\.$/,
    );
    // Never "with your mods": whether the game saw them is not known yet.
    expect(line).not.toContain('with your mods');
  });

  it('says a step down still showed the mods, and from what', () => {
    expect(
      lastLaunchLine(
        info({ mechanism: 'linked files', note: 'the view could not mount: the test hook refused it' }),
      ),
    ).toBe(
      'Last launch: with your mods, from linked files: the view could not mount: the test hook refused it.',
    );
  });

  it('blames the AppArmor restriction in the words the wrapper used', () => {
    const line = lastLaunchLine(
      info({
        modsApplied: false,
        mechanism: 'untouched',
        note:
          "Ubuntu's AppArmor blocks the user namespace Agora's Linux view needs. Install Agora's AppArmor profile (see docs/CLI.md, Linux setup) and launch again.",
      }),
    );
    expect(line).toContain("Ubuntu's AppArmor blocks the user namespace");
    expect(line).toContain('docs/CLI.md');
  });

  it('says nothing off Linux, or before the wrapper has run the instance', () => {
    expect(lastLaunchLine(info({ supported: false }))).toBeNull();
    expect(lastLaunchLine(info({ at: null }))).toBeNull();
  });
});
