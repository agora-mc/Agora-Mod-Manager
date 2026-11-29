import type { PackEntryOutcome, PackImportReport } from './tauri';


/** The entries a user action could still get installed. */
export function needsActionOutcomes(report: PackImportReport): PackEntryOutcome[] {
  return report.outcomes.filter((outcome) => outcome.status === 'needs_action');
}

/**
 * Entries that could not be downloaded for lack of a connection. They carry no
 * Settings action: they wait for the user to be online and try again.
 */
export function offlineOutcomes(report: PackImportReport): PackEntryOutcome[] {
  return needsActionOutcomes(report).filter((outcome) => outcome.action === null);
}

export function failedOutcomes(report: PackImportReport): PackEntryOutcome[] {
  return report.outcomes.filter((outcome) => outcome.status === 'failed');
}

/** Entries stopped because the download differs from the hash the modpack lists. */
export function confirmHashOutcomes(report: PackImportReport): PackEntryOutcome[] {
  return needsActionOutcomes(report).filter((outcome) => outcome.action === 'confirm_hash');
}

/**
 * Installed and matching the hash the modpack lists, where the source published
 * no checksum of its own: only the modpack vouches for these, and the reason
 * says so. They are not "verified" by the source.
 */
export function packOnlyOutcomes(report: PackImportReport): PackEntryOutcome[] {
  return report.outcomes.filter(
    (outcome) => outcome.status === 'installed'
      && outcome.verified_against_pack
      && outcome.reason !== null
      && !outcome.already_installed,
  );
}

/** Installed, but not checked against a hash the pack pinned. */
export function uncheckedOutcomes(report: PackImportReport): PackEntryOutcome[] {
  return report.outcomes.filter(
    (outcome) => outcome.status === 'installed'
      && !outcome.verified_against_pack
      // A file already there with no pin to check it against is the user's, not unchecked.
      && outcome.already_installed !== 'unpinned',
  );
}

/** A report needs the user's eyes unless every mod installed and was checked. */
export function importHasIssues(report: PackImportReport): boolean {
  return (
    report.installed !== report.total
    || report.warnings.length > 0
    || uncheckedOutcomes(report).length > 0
    || packOnlyOutcomes(report).length > 0
  );
}

/** "4 of 5 mods installed." Counts come from the outcomes, never from the pack's own claim. */
export function importHeadline(report: PackImportReport): string {
  const noun = report.total === 1 ? 'mod' : 'mods';
  return `${report.installed} of ${report.total} ${noun} installed.`;
}

/**
 * Fold the result of retrying entries into the earlier report: each retried
 * entry replaces its earlier outcome, everything else stays as it was.
 * `wasRetried` says which earlier outcomes were sent (every needs-action one by
 * default), in the order they were sent.
 */
export function mergeRetry(
  previous: PackImportReport,
  retried: PackImportReport,
  wasRetried: (outcome: PackEntryOutcome) => boolean = (outcome) => outcome.status === 'needs_action',
): PackImportReport {
  const queue = [...retried.outcomes];
  const outcomes = previous.outcomes.map((outcome) => {
    if (!wasRetried(outcome)) return outcome;
    return queue.shift() ?? outcome;
  });
  return {
    ...previous,
    outcomes,
    installed: outcomes.filter((outcome) => outcome.status === 'installed').length,
    total: outcomes.length,
    warnings: [...previous.warnings, ...retried.warnings],
  };
}
