import { formatCompactNumber } from '@/features/library/format';
import type { BrowseItem, BrowseItemContext } from './types';

export function CuratedBadge() {
  return (
    <span className="browse-curated-badge">
      Curated
    </span>
  );
}

/**
 * The Kit marker (MASTER_SPEC §34.1 item 5): a small pack meant to be added on
 * top of an instance that already exists. It wears the same badge as Curated so
 * the card keeps one label style.
 */
export function KitBadge() {
  return (
    <span
      className="browse-curated-badge"
      title="A Kit: a pack to add on top of an existing instance"
    >
      Kit
    </span>
  );
}

export function BrowseContextLabels({ context }: { context: BrowseItemContext | null }) {
  if (!context || !context.installed) return null;
  return (
    <div className="browse-context-labels">
      {context.installed && (
        <span className="browse-context-label browse-context-label--installed">Installed</span>
      )}
    </div>
  );
}

export function BrowseStats({ item }: { item: BrowseItem }) {
  if (item.source === 'curated' && item.netScore !== null) {
    // Read-only. The vote arrows are on the mod's page, so the numbers here are
    // plain text: no arrow glyphs that look like buttons. The net score (ups
    // minus downs) lives in the tooltip rather than the card face.
    return (
      <p
        className="browse-stats"
        title={`Net score ${item.netScore}: upvotes minus downvotes. Votes are cast on the mod's page.`}
        aria-label={`${item.upvotes ?? 0} upvotes, ${item.downvotes ?? 0} downvotes, net score ${item.netScore}`}
      >
        <span>{item.upvotes ?? 0} up</span> · <span>{item.downvotes ?? 0} down</span>
      </p>
    );
  }

  const values: string[] = [];
  if (item.downloads !== null) {
    // Technic reports installs, not downloads.
    const noun = item.source === 'technic' ? 'installs' : 'downloads';
    values.push(`${formatCompactNumber(item.downloads)} ${noun}`);
  }
  if (item.follows !== null) {
    // For Technic this field carries the platform's like counter (`ratings`),
    // not a follower count, so it must not be labelled "followers".
    const noun = item.source === 'technic' ? 'likes' : 'followers';
    values.push(`${formatCompactNumber(item.follows)} ${noun}`);
  }
  return values.length > 0 ? <p className="browse-stats">{values.join(' · ')}</p> : null;
}

export function BrowseVersions({ item }: { item: BrowseItem }) {
  if (item.supportedVersions.length === 0) return null;
  const stableVersions = item.supportedVersions
    .filter((version) => /^\d+\.\d+(?:\.\d+)?$/.test(version))
    .sort((left, right) => left.localeCompare(right, undefined, { numeric: true }));
  let summary: string;
  if (item.supportedVersions.length > 6 && stableVersions.length >= 2) {
    summary = `${stableVersions[0]}–${stableVersions[stableVersions.length - 1]} · ${item.supportedVersions.length} supported versions`;
  } else if (item.supportedVersions.length > 4) {
    summary = `${item.supportedVersions.slice(0, 2).join(', ')} · ${item.supportedVersions.length} supported versions`;
  } else {
    summary = item.supportedVersions.join(', ');
  }
  return (
    <p className="browse-versions" title={item.supportedVersions.join(', ')}>
      MC {summary}
    </p>
  );
}
