/**
 * Adding several library items to one instance, one at a time, through the same single-item path
 * one add takes. An archive with a FOMOD installer asks its questions first and the queue waits
 * for the answer; an item the game's rules cannot place is reported by name and the rest still
 * run. The instance's Content tab and the Library page both add through here, so the summary line
 * a person reads is the same in both places.
 */

/** What one add did, as the queue needs to know it. */
export type AddStep = 'added' | 'needs_installer' | 'already_in_instance';

export interface AddQueueEntry {
  /** The name this entry is reported under. */
  name: string;
  /** The library already stored this item, so nothing was imported for it. */
  alreadyInLibrary?: boolean;
}

export interface AddQueueFailure {
  name: string;
  reason: string;
}

export interface AddQueueReport {
  added: number;
  /** Entries that stopped at their installer's questions. */
  needsInstaller: number;
  /** Names of items the library already stored; only an import fills these in. */
  alreadyInLibrary: string[];
  /** Names of items this instance already had. Not a failure: the outcome the person wanted. */
  alreadyInInstance: string[];
  failures: AddQueueFailure[];
}

/**
 * Add each entry in turn. `addOne` is the single-item path; when it says the item needs its
 * installer, `whenNeedsInstaller` runs and is awaited before the next entry, so a wizard's answer
 * lands before the queue moves on. A failure is recorded and the queue continues.
 */
export async function runAddQueue<T extends AddQueueEntry>(
  entries: T[],
  addOne: (entry: T) => Promise<AddStep>,
  whenNeedsInstaller?: (entry: T) => void | Promise<void>,
): Promise<AddQueueReport> {
  const report: AddQueueReport = {
    added: 0,
    needsInstaller: 0,
    alreadyInLibrary: [],
    alreadyInInstance: [],
    failures: [],
  };
  for (const entry of entries) {
    if (entry.alreadyInLibrary) report.alreadyInLibrary.push(entry.name);
    try {
      const step = await addOne(entry);
      if (step === 'needs_installer') {
        report.needsInstaller += 1;
        if (whenNeedsInstaller) await whenNeedsInstaller(entry);
      } else if (step === 'already_in_instance') {
        report.alreadyInInstance.push(entry.name);
      } else {
        report.added += 1;
      }
    } catch (error) {
      report.failures.push({
        name: entry.name,
        reason: error instanceof Error ? error.message : 'Something went wrong. Try again.',
      });
    }
  }
  return report;
}

/**
 * A reason as part of one sentence: one line, and no trailing stop, so the summary stays one line
 * and does not end in two.
 */
function inlineReason(reason: string): string {
  return reason.replace(/\s+/g, ' ').trim().replace(/\.+$/, '') || 'Something went wrong';
}

/**
 * The one summary line: "Added 5. 1 needs its installer answered. 1 failed: Odin.zip: could not
 * read it." `null` when the queue has nothing to report.
 */
export function describeAddQueue(report: AddQueueReport): string | null {
  const parts: string[] = [];
  if (report.added > 0) parts.push(`Added ${report.added}.`);
  if (report.needsInstaller === 1) parts.push('1 needs its installer answered.');
  else if (report.needsInstaller > 1) parts.push(`${report.needsInstaller} need their installer answered.`);
  for (const name of report.alreadyInLibrary) parts.push(`${name} was already in your library.`);
  for (const name of report.alreadyInInstance) parts.push(`${name} is already in this instance.`);
  if (report.failures.length > 0) {
    const listed = report.failures
      .map((failure) => `${failure.name}: ${inlineReason(failure.reason)}`)
      .join('; ');
    parts.push(`${report.failures.length} failed: ${listed}.`);
  }
  return parts.length === 0 ? null : parts.join(' ');
}
