import { describe, expect, it } from 'vitest';
import type { PackDecision, PackPlanPreview } from '@/lib/tauri';
import {
  groupChanges,
  groupOf,
  HOST_UNDECLARED_REFUSAL,
  identityName,
  issueSeverity,
  issueText,
  openQuestions,
  optionLabel,
  summaryLine,
  UNVERIFIED_REFUSAL,
  withAllFiles,
  withAllVersions,
  withOverrides,
  withSameMod,
  withVersion,
} from './packReview';

const A = 'a'.repeat(64);
const B = 'b'.repeat(64);

function preview(overrides: Partial<PackPlanPreview> = {}): PackPlanPreview {
  return { applicable: true, broken: false, alreadyInstalled: false, decisions: [], issues: [], changes: [], ...overrides };
}

describe('groupOf', () => {
  it('sorts paths into the game folders, case-insensitively', () => {
    expect(groupOf('mods/sodium.jar')).toBe('mods');
    expect(groupOf('Mods/Sodium.jar.disabled')).toBe('mods');
    expect(groupOf('resourcepacks/faithful.zip')).toBe('resourcepacks');
    expect(groupOf('shaderpacks/bsl.zip')).toBe('shaders');
    expect(groupOf('saves/World 1/datapacks/terralith.zip')).toBe('datapacks');
    expect(groupOf('datapacks/global.zip')).toBe('datapacks');
    expect(groupOf('config/sodium-options.json')).toBe('files');
    expect(groupOf('modsextra/notamod.jar')).toBe('files');
  });

  it('keeps a fixed group order and leaves empty groups out', () => {
    const groups = groupChanges([
      { path: 'config/a.toml', change: 'updated' },
      { path: 'mods/b.jar', change: 'added' },
    ]);
    expect(groups.map((group) => group.id)).toEqual(['mods', 'files']);
  });

  it('has no groups for no changes', () => {
    expect(groupChanges([])).toEqual([]);
  });
});

describe('summaryLine', () => {
  it('counts mods by kind, other files, and open questions', () => {
    const plan = preview({
      changes: [
        { path: 'mods/a.jar', change: 'added' },
        { path: 'mods/b.jar', change: 'added' },
        { path: 'mods/c.jar', change: 'updated' },
        { path: 'mods/d.jar', change: 'removed' },
        { path: 'config/e.toml', change: 'added' },
      ],
      decisions: [{ kind: 'sameMod', primaryId: 'jei', first: { project: 'jei' }, second: { sha256: A } }],
    });
    expect(summaryLine(plan, {})).toBe('Adds 2 mods, updates 1, removes 1 · 1 other file · 1 question');
  });

  it('drops the question once it is answered', () => {
    const decision: PackDecision = { kind: 'sameMod', primaryId: 'jei', first: { project: 'jei' }, second: { sha256: A } };
    const plan = preview({ decisions: [decision] });
    const answered = withSameMod({}, decision.first, decision.second, false);
    expect(openQuestions(plan, answered)).toEqual([]);
    expect(summaryLine(plan, answered)).toBe('No game files change');
  });

  it('says so when the pack is already installed', () => {
    expect(summaryLine(preview({ alreadyInstalled: true }), {})).toMatch(/already installed/);
  });

  it('names files without mods plainly', () => {
    expect(summaryLine(preview({ changes: [{ path: 'config/a.toml', change: 'updated' }] }), {})).toBe('1 file');
  });
});

describe('questions with no default', () => {
  it('counts an unanswered local archive and pin mismatch, not a version choice with a default', () => {
    const plan = preview({
      decisions: [
        { kind: 'localArchive', members: [{ memberId: 'm1', name: 'One' }], selected: null },
        {
          kind: 'packPinMismatch',
          members: [],
          instance: { minecraft: '1.20.4', loader: 'fabric', loader_version: null },
          options: ['adapt'],
          migrateUnavailable: 'different loader',
          selected: null,
        },
        {
          kind: 'version', identity: { project: 'sodium' }, reason: 'different_versions',
          installed: A, incoming: B, incomingAvailable: true, options: [A, B], default: A, selected: A,
        },
      ],
    });
    expect(openQuestions(plan, {}).map((decision) => decision.kind)).toEqual(['localArchive', 'packPinMismatch']);
  });
});

describe('bulk answers', () => {
  const version = (project: string, incomingAvailable: boolean): Extract<PackDecision, { kind: 'version' }> => ({
    kind: 'version', identity: { project }, reason: 'different_versions',
    installed: A, incoming: incomingAvailable ? B : null, incomingAvailable,
    options: incomingAvailable ? [A, B] : [A, null], default: A, selected: A,
  });

  it("takes the pack's side only where the pack offers one", () => {
    const choices = withAllVersions({}, [version('sodium', true), version('lithium', false)], 'incoming');
    expect(choices.versions).toEqual([{ identity: { project: 'sodium' }, sha256: B }]);
  });

  it('replaces an earlier answer to the same question rather than adding a second', () => {
    const once = withVersion({}, { project: 'sodium' }, A);
    const twice = withVersion(once, { project: 'sodium' }, B);
    expect(twice.versions).toEqual([{ identity: { project: 'sodium' }, sha256: B }]);
  });

  it('keeps the player files for every file question', () => {
    const file: Extract<PackDecision, { kind: 'file' }> = {
      kind: 'file', path: 'config/a.toml', reason: 'both_modified',
      installed: A, incoming: B, incomingAvailable: true, options: [A, B], default: A, selected: B,
    };
    expect(withAllFiles({}, [file], 'installed').files).toEqual([{ path: 'config/a.toml', sha256: A }]);
  });
});

describe('refusal codes', () => {
  it('names the refusal an archive from an undeclared host gets, which a review can be retried past', () => {
    expect(HOST_UNDECLARED_REFUSAL).toBe('ERR_PROVIDER_ARCHIVE_HOST_UNDECLARED');
    expect(HOST_UNDECLARED_REFUSAL).not.toBe(UNVERIFIED_REFUSAL);
  });

  it('retries that refusal with allow-unverified, which is the only override it takes', () => {
    const request = { operation: { kind: 'updateMembers' as const, members: ['k'] } };
    expect(withOverrides(request, { allowUnverified: true, allowWhileRunning: false, acceptChanged: false })).toEqual({
      operation: { kind: 'updateMembers', members: ['k'], allowUnverified: true },
    });
  });
});

describe('overrides', () => {  it('adds allow-unverified only to operations that download from a source', () => {
    const both = { allowUnverified: true, allowWhileRunning: true, acceptChanged: false };
    expect(withOverrides({ operation: { kind: 'updateMembers', members: ['k'] } }, both)).toEqual({
      operation: { kind: 'updateMembers', members: ['k'], allowUnverified: true },
      allowWhileRunning: true,
    });
    expect(withOverrides({ operation: { kind: 'remove', memberId: 'k' } }, both)).toEqual({
      operation: { kind: 'remove', memberId: 'k' },
      allowWhileRunning: true,
    });
  });

  it('changes nothing without an override', () => {
    const request = { operation: { kind: 'updateAll' as const } };
    expect(withOverrides(request, { allowUnverified: false, allowWhileRunning: false, acceptChanged: false })).toEqual(request);
  });

  it('accepts a changed source only for a catalog add', () => {
    const accept = { allowUnverified: false, allowWhileRunning: false, acceptChanged: true };
    expect(withOverrides({ operation: { kind: 'addCatalog', catalog: 'cozy' } }, accept)).toEqual({
      operation: { kind: 'addCatalog', catalog: 'cozy', acceptChanged: true },
    });
    expect(withOverrides({ operation: { kind: 'updateAll' } }, accept)).toEqual({ operation: { kind: 'updateAll' } });
  });
});

describe('labels', () => {
  it('names each option by where it comes from and marks the current choice', () => {
    const decision = { installed: A, incoming: B, default: A };
    expect(optionLabel(A, decision, 'file')).toBe('Keep mine (current choice)');
    expect(optionLabel(B, decision, 'file')).toBe("Use the pack's");
    expect(optionLabel(null, decision, 'version')).toBe('Remove it');
    expect(optionLabel(null, { installed: null, incoming: B, default: B }, 'version')).toBe('Leave it out');
  });

  it('shows what blocks red, what may break the game amber, and the rest as notes', () => {
    expect(issueSeverity({ kind: 'cannotVerify', path: 'mods/a.jar', dependency: null })).toBe('note');
    expect(issueSeverity({ kind: 'requiredDependency', path: 'mods/a.jar', dependency: 'sodium', wrongVersion: false })).toBe('blocks');
    expect(issueSeverity({ kind: 'nothingSelected', packName: 'Kit' })).toBe('blocks');
    expect(issueSeverity({ kind: 'declaredIncompatibility', path: 'mods/a.jar', incompatible: 'optifine' })).toBe('blocks');
    expect(issueSeverity({ kind: 'unverifiableIncompatibility', path: 'mods/a.jar', incompatible: 'optifine' })).toBe(
      'warning',
    );
  });

  it('says a break Agora cannot check in its own words, not as a missing dependency', () => {
    expect(issueText({ kind: 'unverifiableIncompatibility', path: 'mods/sodium.jar', incompatible: 'iris' })).toBe(
      "sodium.jar says it breaks some versions of iris. Agora can't tell whether yours is one of them.",
    );
    expect(issueText({ kind: 'declaredIncompatibility', path: 'mods/sodium.jar', incompatible: 'iris' })).toBe(
      'sodium.jar says it does not work with iris.',
    );
  });

  it('tells two mods with the same project name apart by where they come from', () => {
    expect(identityName({ project: 'sodium' })).not.toBe(
      identityName({ provider_project: { provider: 'modrinth', project: 'sodium' } }),
    );
  });
});
