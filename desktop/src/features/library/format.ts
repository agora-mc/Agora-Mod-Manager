/** Sizes, counts and names as a person reads them. */

/** A size as a person reads it. */
export function formatSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return 'unknown size';
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${bytes} bytes`;
}

/**
 * "1 item", "3 items". The count is written the way the reader's locale writes numbers.
 *
 * A noun that does not simply take an `s` passes its own plural: `plural(n, 'entry', 'entries')`.
 */
export function plural(count: number, noun: string, many = `${noun}s`): string {
  return `${count.toLocaleString()} ${count === 1 ? noun : many}`;
}

/**
 * A count too large to read at a glance, written short: 4,500 → "4.5K", 1,234,567 → "1.2M".
 *
 * Download and install counts are evidence of a mod being used, not numbers anybody adds up, and
 * the raw figure pushed the rest of a Browse card out of the row.
 */
export function formatCompactNumber(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return 'Unavailable';
  return new Intl.NumberFormat(undefined, {
    notation: 'compact',
    maximumFractionDigits: 1,
  }).format(value);
}

/**
 * The names of the licence identifiers Agora meets, for the ones that are SPDX ids.
 *
 * Curated entries carry an SPDX identifier (`MIT`, `Apache-2.0`, `LicenseRef-ARR`), and so does a
 * plugin manifest. `mit` in lowercase is Modrinth's own slug for the same licence. Anything else —
 * a licence name an author wrote out, a `LicenseRef-` of their own — is shown exactly as given,
 * because guessing at it would be inventing a licence.
 */
const LICENSE_NAMES: Record<string, string> = {
  'mit': 'MIT License',
  'apache-2.0': 'Apache License 2.0',
  'bsd-2-clause': 'BSD 2-Clause License',
  'bsd-3-clause': 'BSD 3-Clause License',
  'gpl-2.0': 'GNU General Public License v2.0',
  'gpl-2.0-only': 'GNU General Public License v2.0',
  'gpl-2.0-or-later': 'GNU General Public License v2.0 or later',
  'gpl-3.0': 'GNU General Public License v3.0',
  'gpl-3.0-only': 'GNU General Public License v3.0',
  'gpl-3.0-or-later': 'GNU General Public License v3.0 or later',
  'lgpl-3.0': 'GNU Lesser General Public License v3.0',
  'lgpl-3.0-only': 'GNU Lesser General Public License v3.0',
  'lgpl-3.0-or-later': 'GNU Lesser General Public License v3.0 or later',
  'mpl-2.0': 'Mozilla Public License 2.0',
  'cc0-1.0': 'CC0 1.0 Universal',
  'cc-by-4.0': 'Creative Commons Attribution 4.0',
  'cc-by-sa-4.0': 'Creative Commons Attribution-ShareAlike 4.0',
  'unlicense': 'The Unlicense',
  'licenseref-arr': 'All rights reserved',
  'licenseref-proprietary': 'Proprietary',
  'arr': 'All rights reserved',
  'polyform-shield-license-1.0.0': 'PolyForm Shield License 1.0.0',
};

/** A licence identifier as a person reads it; unknown text is shown as it was given. */
export function licenseLabel(identifier: string | null | undefined): string | null {
  if (identifier == null) return null;
  const trimmed = identifier.trim();
  if (trimmed === '') return null;
  return LICENSE_NAMES[trimmed.toLowerCase()] ?? trimmed;
}

/**
 * What to call a snapshot: the name the player gave it, or what it was for, or when it was taken.
 *
 * Agora writes labels for itself — `pre-launch`, `install-4f0a9c2e1b7d3a86`, `pre-restore-…`,
 * `pack-merge` — and those reached the screen as if the player had named them. Only a label the
 * player typed is used as one; anything else is described from the record.
 */
export function snapshotLabel(snapshot: {
  label?: string | null;
  created_at?: string | null;
  effective_origin?: string | null;
}): string {
  const label = snapshot.label?.trim() ?? '';
  // A label Agora generated: never a name, so describe the record instead.
  const generated =
    label === ''
    || label === 'pre-launch'
    || label === 'before-loadout'
    || label === 'pack-merge'
    || label === 'pre-template'
    || label.startsWith('install-')
    || label.startsWith('pre-restore-')
    || label.startsWith('migration-')
    || label.startsWith('crash-doctor');
  if (!generated) return label;
  switch (snapshot.effective_origin) {
    case 'automatic':
      return 'Automatic restore point';
    case 'migration':
      return 'Before a version change';
    case 'lock':
      return 'From a lockfile install';
    default:
      return snapshot.created_at
        ? `Restore point from ${new Date(snapshot.created_at).toLocaleString()}`
        : 'Restore point';
  }
}
