/**
 * How the Library shows the hash check of an installed file. The words come from agora-core's
 * `HashReport` (the `verified` flag and the `basis` text); this only decides which headline goes
 * with them, so a file is never called verified when the core did not verify it.
 *
 * A verified file's headline is the whole message ("Verified", with a check and in green); the
 * core's basis and the hash are behind the block's "Details" button. An unverified file is a
 * warning, so its basis stays visible.
 */

import type { CatalogHash, HashOrigin } from './api';

export interface HashOutcome {
  tone: 'verified' | 'unverified';
  headline: string;
  /** The core's own explanation, shown as written. */
  basis: string;
  /** Set when a differing expectation was accepted on purpose (`install anyway`). */
  acceptedPast: string | null;
}

const ORIGIN_LABEL: Record<HashOrigin, string> = {
  curator_pin: 'the curator’s pinned hash for this file',
  previous_install: 'the hash this file had when it was installed before',
};

export function hashOutcome(hash: CatalogHash): HashOutcome {
  return {
    tone: hash.verified ? 'verified' : 'unverified',
    headline: hash.verified
      ? 'Verified'
      : 'Not verified: no published hash checked this file.',
    basis: hash.basis,
    acceptedPast: hash.confirmedPast
      ? `Installed anyway: the file differed from ${ORIGIN_LABEL[hash.confirmedPast]}.`
      : null,
  };
}
