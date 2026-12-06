/**
 * The one line the Instances page shows for the last launch through `agora games wrap`.
 *
 * The wrapper's own account of a launch goes to its log, because Steam throws a game's standard
 * error away; this is the same outcome, said in one sentence. It never claims the mods were shown
 * when they were not: the view, a step down to linked or copied files, a launch the wrapper left
 * untouched, and one that has not ended are four different lines.
 */

import type { LastWrapInfo } from './api';

/** The line for a wrapper launch, or null when there is nothing to say. */
export function lastLaunchLine(info: LastWrapInfo): string | null {
  if (!info.supported || info.at === null) return null;
  if (info.startedOnly) {
    // The wrapper recorded the start and no end: the game may be running, or Steam stopped the
    // wrapper before it could say how it ended. Never "with your mods" — that is not known.
    return `Last launch: started ${startedWhen(info.at)}, still running or stopped before Agora could record how it ended. See the wrap log.`;
  }
  if (!info.modsApplied) {
    return info.note === null
      ? 'Last launch: without your mods.'
      : `Last launch: without your mods: ${info.note}.`;
  }
  if (info.note === null) return 'Last launch: with your mods (Linux view).';
  // A step down still shows the instance's content, but from the deployment folder instead of the
  // overlay, so the line says which and why.
  const from = info.mechanism === '' ? 'from the instance folder' : `from ${info.mechanism}`;
  return `Last launch: with your mods, ${from}: ${info.note}.`;
}

/**
 * The run's start as the page reads it, in local date and time. The wrapper writes RFC 3339, which
 * carries its own offset; a stamp that does not parse is shown as it came rather than as "Invalid
 * Date".
 */
function startedWhen(at: string): string {
  const parsed = new Date(at);
  if (Number.isNaN(parsed.getTime())) return at;
  return new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' }).format(
    parsed,
  );
}
