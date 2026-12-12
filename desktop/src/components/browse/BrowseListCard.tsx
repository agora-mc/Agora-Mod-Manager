import { useEffect } from 'react';
import { Check, ExternalLink } from 'lucide-react';
import { cacheCatalogIcon } from '../../features/library/api';
import { BrowseIcon } from './BrowseIcon';
import { BrowseContextLabels, BrowseStats, BrowseVersions, BrowseVotes, CuratedBadge, KitBadge } from './BrowseContextLabels';
import type { BrowseCardProps } from './types';
import { sourceLabel } from './sourceLabel';
import { downloadSourceLabel, downloadSourcesOf, openExternalUrl } from '../../lib/tauri';

function sourceSummary(item: BrowseCardProps['item']): string {
  const source = sourceLabel(item);
  if (item.author) return `by ${item.author} · ${source}`;
  if (item.registryItem?.download_strategy) {
    // Name the preferred download source, and say how many backups stand
    // behind it rather than listing every one in a card subtitle.
    const sources = downloadSourcesOf(item.registryItem);
    const preferred = downloadSourceLabel(sources[0].strategy);
    const backups = sources.length - 1;
    return backups > 0
      ? `${source} · downloads from ${preferred}, ${backups} backup ${backups > 1 ? 'sources' : 'source'}`
      : `${source} · ${preferred}`;
  }
  return source;
}

export function BrowseListCard({ item, context, onSelectMod, selected = false, onToggleSelect }: BrowseCardProps) {
  // While this icon is shown online, keep a copy so the Library can show it offline. A failed
  // save is never an error for the page.
  useEffect(() => {
    if (item.source === 'curated') {
      void cacheCatalogIcon(item.id, item.iconUrl);
    }
  }, [item.id, item.source, item.iconUrl]);

  return (
    <li
      className={[
        'browse-list-card',
        onToggleSelect ? 'browse-card--selectable' : '',
        selected ? 'browse-card--selected' : '',
      ].join(' ')}
      role={onToggleSelect ? 'button' : undefined}
      tabIndex={onToggleSelect ? 0 : undefined}
      aria-pressed={onToggleSelect ? selected : undefined}
      onClick={onToggleSelect}
      onKeyDown={(event) => {
        if (!onToggleSelect || event.target !== event.currentTarget) return;
        if (event.key === 'Enter' || event.key === ' ') {
          event.preventDefault();
          onToggleSelect();
        }
      }}
    >
      {selected && (
        <span className="browse-card-check" aria-hidden>
          <Check size={14} />
        </span>
      )}
      <div className="browse-list-card__layout">
        <BrowseIcon iconUrl={item.iconUrl} name={item.name} className="browse-list-card__icon" />
        <div className="browse-list-card__main">
          <div className="browse-card-title-row">
            <h3 className="browse-card-title">{item.name}</h3>
            {item.source === 'curated' && <CuratedBadge />}
            {item.contentType === 'pack' && item.registryItem?.pack_role === 'kit' && <KitBadge />}
          </div>
          <p className="browse-card-source">{sourceSummary(item)}</p>
          {item.description && <p className="browse-list-card__description">{item.description}</p>}
          {item.categories.length > 0 && (
            <div className="browse-list-card__categories browse-category-list">
              {item.categories.slice(0, 4).map((category) => <span key={category}>{category.replace(/[-_]/g, ' ')}</span>)}
            </div>
          )}
          <div className="browse-list-card__inline-stats"><BrowseStats item={item} /></div>
          <BrowseVersions item={item} />
          {context?.whyRecommended && <p className="browse-recommendation">Why: {context.whyRecommended}</p>}
        </div>
        <aside className="browse-list-card__side">
          <BrowseStats item={item} />
          {/* Once, here: at every width (unlike the stats line, which moves between columns). */}
          <BrowseVotes item={item} />
          <div className="browse-list-card__actions">
            <BrowseContextLabels context={context} />
            <div className="browse-card-action-row">
              <button
                type="button"
                onClick={(event) => {
                  event.stopPropagation();
                  onSelectMod?.(item.id);
                }}
                className="browse-primary-action"
              >
                View Details
              </button>
              {item.sourcePageUrl && (
                <button
                  type="button"
                  onClick={(event) => {
                    // `target="_blank"` is inert inside the Tauri webview, so
                    // the link has to go through the OS opener instead.
                    event.stopPropagation();
                    void openExternalUrl(item.sourcePageUrl!);
                  }}
                  className="browse-source-link"
                >
                  View source <ExternalLink aria-hidden size={12} />
                </button>
              )}
            </div>
          </div>
        </aside>
      </div>
    </li>
  );
}
