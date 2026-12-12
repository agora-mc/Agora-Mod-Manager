/**
 * What an install of a catalog entry came to, shown under its Browse card and on its mod page: a
 * refusal with its "Install anyway", the plan that names unmet frameworks, the placed file and its
 * hash check, or the installer's questions (the FOMOD wizard, from the content slice's folder).
 */

import { useState } from 'react';
import { ShieldCheck } from 'lucide-react';
import { formatBytes } from '@/components/installed-content/contentTableState';
import { FomodWizard } from '../fomod';
import { COMPATIBILITY_WARNING, type CatalogInstallReply, type CatalogUnmetFramework } from './api';
import { hashOutcome } from './hashOutcome';
import type { EntryState } from './useCatalogInstall';

interface EntryOutcomeProps {
  result: EntryState | undefined;
  /** Retry after accepting the refusal shown (a changed file, another version or store). */
  onInstallAnyway: () => void;
  /** Install past an unmet framework (the answer to "this mod needs..."). */
  onInstallWithoutFrameworks: () => void;
  onDismiss: () => void;
  /** Go to the entry that provides a framework. */
  onOpenEntry: (id: string) => void;
}

/** The refusal or result of an install, or nothing while there is none (or it is still running). */
export function EntryOutcome({ result, onInstallAnyway, onInstallWithoutFrameworks, onDismiss, onOpenEntry }: EntryOutcomeProps) {
  if (result?.status === 'error') {
    return (
      <div role="alert" className="mt-3 space-y-2 rounded-lg border border-destructive/50 bg-destructive/10 p-3 text-sm">
        <p className="text-destructive">Not installed: {result.message}</p>
        {result.retry && (
          <>
            <p className="text-muted-foreground">
              {result.retry === 'compatibility' ? COMPATIBILITY_WARNING
                : 'The file has changed since the Agora team checked it, or since you last installed it. Install it only if you trust where it came from.'}
            </p>
            <button
              type="button"
              onClick={onInstallAnyway}
              className="rounded-lg border border-border bg-card px-3 py-1.5 text-xs font-medium hover:bg-accent"
            >
              Install anyway
            </button>
          </>
        )}
      </div>
    );
  }
  if (result?.status === 'done') {
    return (
      <div className="mt-3 border-t border-border pt-3">
        <CatalogResult
          reply={result.reply}
          onInstallWithoutFrameworks={onInstallWithoutFrameworks}
          onDismiss={onDismiss}
          onOpenEntry={onOpenEntry}
        />
      </div>
    );
  }
  return null;
}

interface UnmetFrameworksProps {
  unmet: CatalogUnmetFramework[];
  /** Offer to install past them. Absent once the mod is in the instance, when there is nothing to go past. */
  onInstallAnyway?: () => void;
  onDismiss?: () => void;
  onOpenEntry: (id: string) => void;
  /** Says the mod is already installed without them, which only the install outcomes may claim. */
  installedAnyway?: boolean;
}

/**
 * The named warning for required frameworks that are unmet, like the amber "Install anyway" box of
 * Minecraft's install review. Nothing proceeds on its own: going on takes this one explicit button.
 */
export function UnmetFrameworks({ unmet, onInstallAnyway, onDismiss, onOpenEntry, installedAnyway = false }: UnmetFrameworksProps) {
  if (unmet.length === 0) return null;
  const links = unmet.flatMap((framework) => (framework.catalogEntry ? [framework.catalogEntry] : []));
  const uniqueLinks = links.filter((link, index) => links.findIndex((other) => other.id === link.id) === index);
  return (
    <div role="alert" className="mt-2 space-y-2 rounded-lg border border-amber-500/50 p-3" data-testid="catalog-unmet-frameworks">
      {installedAnyway && <p className="font-medium">Installed anyway, as you chose.</p>}
      <ul className="space-y-1">
        {unmet.map((framework) => (
          <li key={framework.framework + (framework.minVersion ?? '')}>
            {framework.message}
          </li>
        ))}
      </ul>
      <div className="flex flex-wrap items-center gap-2">
        {uniqueLinks.map((link) => (
          <button
            key={link.id}
            type="button"
            onClick={() => onOpenEntry(link.id)}
            className="rounded-lg bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90"
          >
            Get {link.name}
          </button>
        ))}
        {onInstallAnyway && (
          <button
            type="button"
            onClick={onInstallAnyway}
            className="rounded-lg border border-amber-500/60 px-3 py-1.5 text-xs font-medium hover:bg-amber-500/10"
          >
            Install anyway
          </button>
        )}
        {onDismiss && (
          <button
            type="button"
            onClick={onDismiss}
            className="rounded-lg border border-input px-3 py-1.5 text-xs font-medium hover:bg-accent"
          >
            Not now
          </button>
        )}
      </div>
    </div>
  );
}

interface CatalogResultProps {
  reply: CatalogInstallReply;
  onInstallWithoutFrameworks: () => void;
  onDismiss: () => void;
  onOpenEntry: (id: string) => void;
}

export function CatalogResult({ reply, onInstallWithoutFrameworks, onDismiss, onOpenEntry }: CatalogResultProps) {
  // The wizard's state. This component only renders once the install is done, and a new install
  // unmounts it first, so each run starts with the wizard open.
  const [wizard, setWizard] = useState<'open' | 'closed' | 'installed'>('open');
  // A verified file's basis and hash are collapsed: "Verified" already said the rest.
  const [hashDetails, setHashDetails] = useState(false);
  // A manual-link question is answered in its own dialog; a card never gets one.
  if (
    reply.state === 'manual_download'
    || reply.state === 'wrong_file_name'
    || reply.state === 'needs_checksum'
  ) {
    return (
      <p className="text-sm text-muted-foreground">
        Choose the downloaded file in the download dialog.
      </p>
    );
  }
  const size = reply.size !== null ? ` (${formatBytes(reply.size)})` : '';
  const frameworkNotes = reply.frameworks.map((framework) =>
    framework.foundVersion
      ? `${framework.name} ${framework.foundVersion}`
      : `${framework.name} is installed, but its version cannot be read`,
  );
  const warnings = reply.warnings.map((warning) => (
    <li key={warning} className="text-amber-700 dark:text-amber-300">
      {warning}
    </li>
  ));

  switch (reply.state) {
    case 'dry_run':
      return (
        <div className="space-y-1 text-sm" data-testid="catalog-preview">
          <p>
            Would download {reply.fileName}{size} from {reply.source}. Nothing has been downloaded.
          </p>
          {frameworkNotes.length > 0 && <p className="text-muted-foreground">Found: {frameworkNotes.join('; ')}.</p>}
          {warnings.length > 0 && <ul className="space-y-1">{warnings}</ul>}
          <UnmetFrameworks
            unmet={reply.unmetFrameworks}
            onInstallAnyway={onInstallWithoutFrameworks}
            onDismiss={onDismiss}
            onOpenEntry={onOpenEntry}
          />
        </div>
      );
    case 'already_installed':
      return (
        <div className="text-sm">
          <p data-testid="catalog-already">
            {reply.sameRelease
              ? `Already in this instance${reply.installedRelease ? ` (version ${reply.installedRelease})` : ''}. Nothing changed.`
              : `This instance has version ${reply.installedRelease ?? 'an earlier one'}; the catalog offers ${reply.release ?? 'another version'}. Nothing changed.`}
          </p>
          {warnings.length > 0 && <ul className="space-y-1">{warnings}</ul>}
          <UnmetFrameworks unmet={reply.unmetFrameworks} onOpenEntry={onOpenEntry} />
        </div>
      );
    case 'placed': {
      const outcome = hashOutcome(reply.hash);
      return (
        <div className="space-y-2 text-sm" data-testid="catalog-placed">
          <p>
            Installed {reply.itemName} into {reply.mountPath}.
          </p>
          <div className="rounded-lg border border-border p-3" data-testid="catalog-hash">
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
              <p
                className={outcome.tone === 'verified' ? 'flex items-center gap-1.5 font-medium text-emerald-700 dark:text-emerald-300' : 'font-medium'}
                data-testid="catalog-hash-headline"
              >
                {outcome.tone === 'verified' && <ShieldCheck className="size-4 shrink-0" aria-hidden="true" />}
                {outcome.headline}
              </p>
              {outcome.tone === 'verified' && (
                <button
                  type="button"
                  aria-expanded={hashDetails}
                  onClick={() => setHashDetails((shown) => !shown)}
                  className="text-xs font-medium text-muted-foreground underline-offset-4 hover:underline"
                >
                  Details
                </button>
              )}
            </div>
            {(outcome.tone !== 'verified' || hashDetails) && (
              <p className="text-muted-foreground">{outcome.basis}</p>
            )}
            {outcome.acceptedPast && <p className="text-amber-700 dark:text-amber-300">{outcome.acceptedPast}</p>}
            {(outcome.tone !== 'verified' || hashDetails) && (
              <p className="font-mono text-xs text-muted-foreground">sha-256 {reply.hash.sha256.slice(0, 16)}…</p>
            )}
          </div>
          {warnings.length > 0 && <ul className="space-y-1">{warnings}</ul>}
          <UnmetFrameworks unmet={reply.unmetFrameworks} onOpenEntry={onOpenEntry} installedAnyway />
        </div>
      );
    }
    case 'needs_installer':
      return (
        <div className="space-y-3 text-sm" data-testid="catalog-needs-installer">
          <p>
            {reply.itemName} has an installer with questions. Answer them to finish the install. {reply.reason}
          </p>
          {warnings.length > 0 && <ul className="space-y-1">{warnings}</ul>}
          <UnmetFrameworks unmet={reply.unmetFrameworks} onOpenEntry={onOpenEntry} />
          {wizard === 'open' && (
            <FomodWizard
              contentId={reply.contentItemId}
              instanceId={reply.instanceId}
              onClose={() => setWizard('closed')}
              onInstalled={() => setWizard('installed')}
            />
          )}
          {wizard === 'closed' && (
            <p data-testid="catalog-installer-closed">
              The installer was closed. The mod stays in your Library, and nothing has been added to the instance yet.
            </p>
          )}
          {wizard === 'installed' && (
            <p data-testid="catalog-installer-done">The installer finished. The wizard says what was added.</p>
          )}
        </div>
      );
  }
}
