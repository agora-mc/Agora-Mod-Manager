import { describe, expect, it } from 'vitest';

import { formatCompactNumber, licenseLabel, plural, snapshotLabel } from './format';

describe('counts and names as a person reads them', () => {
  it('puts a count with its noun in the right number', () => {
    // The blind test read "1 enabled mods" on a one-mod instance (L16).
    expect(plural(1, 'enabled mod')).toBe('1 enabled mod');
    expect(plural(0, 'enabled mod')).toBe('0 enabled mods');
    expect(plural(3, 'entry', 'entries')).toBe('3 entries');
    expect(plural(1, 'entry', 'entries')).toBe('1 entry');
  });

  it('writes a large count short instead of as a raw figure', () => {
    expect(formatCompactNumber(4500)).toBe('4.5K');
    expect(formatCompactNumber(1_234_567)).toBe('1.2M');
    expect(formatCompactNumber(12)).toBe('12');
    expect(formatCompactNumber(null)).toBe('Unavailable');
  });

  it('names a licence it knows and leaves anything else alone', () => {
    expect(licenseLabel('MIT')).toBe('MIT License');
    // Modrinth sends its own lowercase slug for the same licence.
    expect(licenseLabel('mit')).toBe('MIT License');
    expect(licenseLabel('LGPL-3.0')).toBe('GNU Lesser General Public License v3.0');
    expect(licenseLabel('LicenseRef-ARR')).toBe('All rights reserved');
    // A name the author wrote out is not a code Agora can translate.
    expect(licenseLabel('PolyForm Shield License 1.0.0')).toBe('PolyForm Shield License 1.0.0');
    expect(licenseLabel('My own terms')).toBe('My own terms');
    expect(licenseLabel(null)).toBeNull();
  });

  it('describes a snapshot Agora named for itself instead of showing its internal label', () => {
    // A label the player typed is theirs and is shown as it is.
    expect(snapshotLabel({ label: 'Before the shader pack', created_at: '2026-01-05T10:00:00Z' }))
      .toBe('Before the shader pack');
    // Agora's own labels are not names.
    expect(
      snapshotLabel({
        label: 'install-4f0a9c2e1b7d3a86',
        created_at: '2026-01-05T10:00:00Z',
        effective_origin: 'automatic',
      }),
    ).toBe('Automatic restore point');
    expect(snapshotLabel({ label: 'pre-launch', created_at: '2026-01-05T10:00:00Z' })).toMatch(
      /^Restore point from /,
    );
    expect(snapshotLabel({ label: null, created_at: null, effective_origin: 'migration' })).toBe(
      'Before a version change',
    );
  });
});
