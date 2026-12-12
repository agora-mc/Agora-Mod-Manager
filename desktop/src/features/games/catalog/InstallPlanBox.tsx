/**
 * "What Install will do", on a catalog entry's page: the install planned for the chosen instance
 * (the core's dry run, which downloads and changes nothing) in plain words. Where the file comes
 * from, which file, the checks Agora makes on it, and which frameworks it needs that the instance
 * has or lacks, each linking to its own page when the catalog has it.
 *
 * Nothing here shows a file-name pattern as a file name (a page Agora does not download from only
 * gives a pattern, such as `*-32444-*.zip`), and long addresses wrap instead of running out of the box.
 */

import { useEffect, useState, type ReactNode } from 'react';
import { CheckCircle2, CircleAlert, Download, FileArchive, Puzzle, ShieldCheck, ShieldAlert } from 'lucide-react';
import { formatBytes } from '@/components/installed-content/contentTableState';
import { formatError, openExternalUrl } from '@/lib/tauri';
import { isGamesError } from '../shared/types';
import {
  COMPATIBILITY_REFUSAL,
  COMPATIBILITY_WARNING,
  installCatalogEntry,
  type CatalogEntry,
  type CatalogInstallReply,
  type CatalogPlan,
} from './api';
import { frameworkEntry } from './browseControls';
import { requirementText, requirementsOf } from './catalogText';
import { pageHost } from './ManualDownloadDialog';

type PlanState =
  | { status: 'idle' }
  | { status: 'loading' }
  | { status: 'error'; message: string; compatibility: boolean }
  | { status: 'loaded'; reply: CatalogInstallReply };

interface InstallPlanBoxProps {
  gameId: string;
  entry: CatalogEntry;
  /** The whole catalog, to link a needed framework to its entry's page. */
  entries: readonly CatalogEntry[];
  instanceId: string;
  instanceName: string;
  /** Changes after an install, so the box plans again ("already installed"). */
  refresh?: number;
  onOpenEntry: (entryId: string) => void;
}

/** The address inside the core's source line ("direct download <url>", "the page at <url>"). */
function urlIn(source: string): string | null {
  const match = /(https?:\/\/\S+)/.exec(source);
  return match ? match[1] : null;
}

/** Whether a file name is a pattern (`*`, `?`) rather than a real name. */
function isPattern(name: string): boolean {
  return /[*?[\]]/.test(name);
}

/** "a .zip file", from a pattern like `*-32444-*.zip`; null when the pattern names no extension. */
function kindOfFile(pattern: string): string | null {
  const match = /\.([A-Za-z0-9]{1,5})$/.exec(pattern);
  return match ? `a .${match[1].toLowerCase()} file` : null;
}

interface Row {
  icon: ReactNode;
  label: string;
  body: ReactNode;
}

function sourceRow(entry: CatalogEntry, plan: CatalogPlan): Row {
  const icon = <Download aria-hidden className="size-4" />;
  if (entry.downloadStrategy === 'github_release') {
    const match = /^GitHub (\S+) release (.+)$/.exec(plan.source);
    return {
      icon,
      label: 'Where it comes from',
      body: match ? (
        <>GitHub: <span className="font-medium">{match[1]}</span>, release {match[2]}</>
      ) : <span className="break-words [overflow-wrap:anywhere]">{plan.source}</span>,
    };
  }
  if (entry.downloadStrategy === 'manual_link') {
    const url = urlIn(plan.source) ?? entry.pageUrl ?? '';
    const host = url ? pageHost(url) : 'its page';
    return {
      icon,
      label: 'Where it comes from',
      body: (
        <>
          {host}. Agora doesn&apos;t download from there: you download the file yourself and choose it, and Agora
          takes it from there.
          {url && (
            <button
              type="button"
              onClick={() => void openExternalUrl(url)}
              className="mt-1 block max-w-full text-left text-xs font-medium text-primary hover:underline [overflow-wrap:anywhere]"
            >
              {url} ↗
            </button>
          )}
        </>
      ),
    };
  }
  const url = urlIn(plan.source);
  return {
    icon,
    label: 'Where it comes from',
    body: (
      <>
        A direct download{url ? ` from ${pageHost(url)}` : ''}.
        {url && <span className="mt-1 block text-xs text-muted-foreground [overflow-wrap:anywhere]">{url}</span>}
      </>
    ),
  };
}

function fileRow(entry: CatalogEntry, plan: CatalogPlan): Row {
  const icon = <FileArchive aria-hidden className="size-4" />;
  if (entry.downloadStrategy === 'manual_link' || isPattern(plan.fileName)) {
    const hint = entry.compatibility.find((compat) => compat.downloadHint)?.downloadHint ?? null;
    const kind = isPattern(plan.fileName) ? kindOfFile(plan.fileName) : null;
    const host = entry.pageUrl ? pageHost(entry.pageUrl) : 'the page';
    return {
      icon,
      label: 'The file',
      body: hint ?? `The ${entry.name} file you download from ${host}${kind ? ` (${kind})` : ''}.`,
    };
  }
  return {
    icon,
    label: 'The file',
    body: (
      <>
        <span className="font-medium [overflow-wrap:anywhere]">{plan.fileName}</span>
        {plan.size !== null && <span className="text-muted-foreground"> ({formatBytes(plan.size)})</span>}
      </>
    ),
  };
}

function checksRow(entry: CatalogEntry, instanceName: string): Row {
  const into = `Then it goes in your Library and into ${instanceName}.`;
  if (entry.downloadStrategy === 'manual_link') {
    const host = entry.pageUrl ? pageHost(entry.pageUrl) : 'The page';
    return {
      icon: <ShieldAlert aria-hidden className="size-4 text-amber-600 dark:text-amber-400" />,
      label: 'Checks',
      body: (
        <>
          <span className="font-medium">No checksum published.</span> {host} doesn&apos;t publish one Agora can read,
          so Agora checks the file&apos;s name, and its contents where the Agora team recorded them, and reports it as
          not verified. {into}
        </>
      ),
    };
  }
  const source = entry.downloadStrategy === 'github_release' ? 'GitHub publishes for it' : 'the catalog lists for it';
  return {
    icon: <ShieldCheck aria-hidden className="size-4 text-emerald-600 dark:text-emerald-400" />,
    label: 'Checks',
    body: (
      <>
        Agora checks the download against the checksum {source}, and stops if it doesn&apos;t match.
        {entry.downloadStrategy === 'github_release' && ' If GitHub publishes none, Agora says the file is not verified.'}
        {' '}{into}
      </>
    ),
  };
}

export function InstallPlanBox({ gameId, entry, entries, instanceId, instanceName, refresh = 0, onOpenEntry }: InstallPlanBoxProps) {
  const [state, setState] = useState<PlanState>({ status: 'idle' });

  useEffect(() => {
    if (!instanceId) {
      setState({ status: 'idle' });
      return;
    }
    let cancelled = false;
    setState({ status: 'loading' });
    installCatalogEntry({
      gameId,
      instanceId,
      entryId: entry.id,
      installAnyway: false,
      allowMissingFrameworks: false,
      dryRun: true,
    })
      .then((reply) => {
        if (!cancelled) setState({ status: 'loaded', reply });
      })
      .catch((error: unknown) => {
        if (cancelled) return;
        setState({
          status: 'error',
          message: formatError(error),
          compatibility: isGamesError(error) && error.coreCode === COMPATIBILITY_REFUSAL,
        });
      });
    return () => {
      cancelled = true;
    };
  }, [gameId, entry.id, instanceId, refresh]);

  return (
    <section className="rounded-xl border border-border bg-card p-4" data-testid="install-plan">
      <h3 className="text-sm font-semibold">What Install will do</h3>
      <p className="mt-0.5 text-xs text-muted-foreground">
        {instanceId ? `For ${instanceName}. Nothing is downloaded or changed until you press Install.` : 'Choose an instance to see what Install will do.'}
      </p>
      {state.status === 'loading' && (
        <p role="status" className="mt-3 text-sm text-muted-foreground">Working it out…</p>
      )}
      {state.status === 'error' && (
        <div role="alert" className="mt-3 space-y-1 rounded-lg border border-amber-500/50 bg-amber-500/10 p-3 text-sm">
          <p className="[overflow-wrap:anywhere]">{state.message}</p>
          {state.compatibility && <p className="text-muted-foreground">{COMPATIBILITY_WARNING}</p>}
        </div>
      )}
      {state.status === 'loaded' && (
        <PlanDetails
          entry={entry}
          entries={entries}
          reply={state.reply}
          instanceName={instanceName}
          onOpenEntry={onOpenEntry}
        />
      )}
    </section>
  );
}

function PlanDetails({ entry, entries, reply, instanceName, onOpenEntry }: {
  entry: CatalogEntry;
  entries: readonly CatalogEntry[];
  reply: CatalogInstallReply;
  instanceName: string;
  onOpenEntry: (entryId: string) => void;
}) {
  if (reply.state === 'manual_download' || reply.state === 'wrong_file_name' || reply.state === 'needs_checksum') {
    // A dry run never asks for the file; a reply like this would be a newer core's.
    return <p className="mt-3 text-sm text-muted-foreground">You download this one yourself. Install opens the steps.</p>;
  }
  const rows: Row[] = [sourceRow(entry, reply), fileRow(entry, reply), checksRow(entry, instanceName)];
  return (
    <div className="mt-3 space-y-3">
      {reply.state === 'already_installed' && (
        <p className="rounded-lg border border-primary/40 bg-primary/5 p-3 text-sm" data-testid="install-plan-already">
          {reply.sameRelease
            ? `${instanceName} already has this${reply.installedRelease ? ` (version ${reply.installedRelease})` : ''}. Install would change nothing.`
            : `${instanceName} has version ${reply.installedRelease ?? 'an earlier one'}; the catalog offers ${reply.release ?? 'another version'}.`}
        </p>
      )}
      <dl className="space-y-3">
        {rows.map((row) => (
          <div key={row.label} className="grid grid-cols-[1.25rem_minmax(0,1fr)] gap-x-2">
            <span className="mt-0.5 text-muted-foreground">{row.icon}</span>
            <div className="min-w-0">
              <dt className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">{row.label}</dt>
              <dd className="mt-0.5 text-sm">{row.body}</dd>
            </div>
          </div>
        ))}
        <div className="grid grid-cols-[1.25rem_minmax(0,1fr)] gap-x-2">
          <span className="mt-0.5 text-muted-foreground"><Puzzle aria-hidden className="size-4" /></span>
          <div className="min-w-0">
            <dt className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">What it needs</dt>
            <dd className="mt-0.5 text-sm">
              <FrameworkList entry={entry} entries={entries} plan={reply} instanceName={instanceName} onOpenEntry={onOpenEntry} />
            </dd>
          </div>
        </div>
      </dl>
      {reply.warnings.length > 0 && (
        <ul className="space-y-1 rounded-lg border border-amber-500/50 bg-amber-500/10 p-3 text-sm">
          {reply.warnings.map((warning) => <li key={warning} className="[overflow-wrap:anywhere]">{warning}</li>)}
        </ul>
      )}
    </div>
  );
}

function FrameworkList({ entry, entries, plan, instanceName, onOpenEntry }: {
  entry: CatalogEntry;
  entries: readonly CatalogEntry[];
  plan: CatalogPlan;
  instanceName: string;
  onOpenEntry: (entryId: string) => void;
}) {
  const met = plan.frameworks;
  const unmet = plan.unmetFrameworks;
  if (met.length === 0 && unmet.length === 0) {
    return <span className="text-muted-foreground">Nothing else: it works on its own.</span>;
  }
  const link = (id: string | null | undefined, name: string) => {
    if (!id) return null;
    return (
      <button type="button" onClick={() => onOpenEntry(id)} className="ml-1 font-medium text-primary hover:underline">
        Open {name}
      </button>
    );
  };
  // The page's own requirement names carry the minimum version.
  const wanted = requirementsOf(entry);
  return (
    <ul className="space-y-1.5" data-testid="install-plan-frameworks">
      {met.map((framework) => {
        const requirement = wanted.find((each) => each.framework === framework.framework);
        const provider = frameworkEntry(entries, framework, entry.id);
        return (
          <li key={`met-${framework.framework}`} className="flex items-start gap-1.5">
            <CheckCircle2 aria-hidden className="mt-0.5 size-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
            <span>
              {requirement ? requirementText(requirement) : framework.name}:{' '}
              {framework.foundVersion
                ? `${instanceName} has ${framework.foundVersion}.`
                : `${instanceName} has it, but Agora can't read its version.`}
              {link(provider?.id, provider?.name ?? framework.name)}
            </span>
          </li>
        );
      })}
      {unmet.map((framework) => {
        const provider = framework.catalogEntry ?? frameworkEntry(entries, framework, entry.id);
        return (
          <li key={`unmet-${framework.framework}`} className="flex items-start gap-1.5">
            <CircleAlert aria-hidden className="mt-0.5 size-4 shrink-0 text-amber-600 dark:text-amber-400" />
            <span>
              {framework.message}
              {link(provider?.id, provider?.name ?? framework.name)}
            </span>
          </li>
        );
      })}
    </ul>
  );
}
