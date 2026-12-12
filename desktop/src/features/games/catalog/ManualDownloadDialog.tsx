/**
 * The dialog for a `manual_link` entry: Agora does not download the file itself, so it sends the
 * player to the page and takes the file they choose. The file is copied into the content store;
 * it is never moved, changed or deleted. The no-checksum and wrong-name questions are answered by
 * the same core install, one step at a time, so the CLI and the dialog cannot disagree.
 */

import { useEffect, useState } from 'react';

import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { formatError, openExternalUrl, pickOpenFile } from '@/lib/tauri';
import { showToast } from '@/components/Toast';
import { isGamesError } from '../shared/types';
import {
  COMPATIBILITY_REFUSAL,
  COMPATIBILITY_WARNING,
  installCatalogEntry,
  lookupManualDownload,
  type CatalogEntry,
  type CatalogInstallReply,
  type ManualDownloadFound,
} from './api';

/** How often the dialog asks the backend whether the file has landed, while it is looking. */
const LOOK_INTERVAL_MS = 2000;

/** The host a page is on, as the dialog names it. A leading `www.` is not part of the name. */
export function pageHost(url: string): string {
  try {
    return (new URL(url).host || url).replace(/^www\./i, '');
  } catch {
    return url.replace(/^www\./i, '');
  }
}

interface FileInstallOptions {
  installAnyway: boolean;
  confirmNoChecksum: boolean;
  ignoreCompatibility?: boolean;
}

type Step =
  | { kind: 'choose' }
  | { kind: 'checksum' | 'wrong-name'; filePath: string; fileName: string; options: FileInstallOptions }
  | { kind: 'compatibility'; filePath: string; message: string; options: FileInstallOptions }
  | { kind: 'installing'; filePath: string }
  | { kind: 'done'; reply: CatalogInstallReply; warnings: string[] }
  | { kind: 'error'; message: string; filePath: string | null };

interface ManualDownloadDialogProps {
  entry: CatalogEntry;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  gameId: string;
  instanceId: string;
  /** The page-level "Allow changed files" switch, for a curator-pin mismatch. */
  installAnyway: boolean;
  /** Called after an install so the Library can reload. */
  onInstalled: () => void;
  /**
   * Where this dialog is in a run of several (a bulk install opens one per entry, in turn). The
   * header says "2 of 3", and Cancel on any but the last says Skip, because closing opens the next.
   */
  queuePosition?: { index: number; total: number };
}

export function ManualDownloadDialog({
  entry,
  open,
  onOpenChange,
  gameId,
  instanceId,
  installAnyway,
  onInstalled,
  queuePosition,
}: ManualDownloadDialogProps) {
  const [step, setStep] = useState<Step>({ kind: 'choose' });
  // The look for the file in the Downloads folder, which "Open page" starts, and the file it found.
  const [looking, setLooking] = useState(false);
  const [found, setFound] = useState<ManualDownloadFound | null>(null);
  useEffect(() => {
    if (open) {
      setStep({ kind: 'choose' });
      setLooking(false);
      setFound(null);
    }
  }, [open]);

  // While the dialog is open and the player has pressed Open page, ask the backend for the newest
  // file this entry names in their Downloads folder. It stops once one is found: the dialog offers
  // Install, and nothing is installed without that click. A folder Agora cannot read says nothing
  // and the poll keeps its quiet rhythm.
  useEffect(() => {
    if (!open || !looking || found) return;
    let cancelled = false;
    const poll = async () => {
      try {
        const hit = await lookupManualDownload({ gameId, instanceId, entryId: entry.id });
        if (!cancelled && hit) setFound(hit);
      } catch {
        // Nothing to show: the next poll asks again.
      }
    };
    void poll();
    const timer = setInterval(() => void poll(), LOOK_INTERVAL_MS);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [open, looking, found, gameId, instanceId, entry.id]);

  const pageUrl = entry.pageUrl ?? '';
  const host = pageHost(pageUrl);
  const hint = entry.compatibility.find((compat) => compat.downloadHint)?.downloadHint ?? null;
  const pattern = entry.compatibility.find((compat) => compat.asset)?.asset ?? '';

  const run = async (
    filePath: string,
    options: FileInstallOptions,
  ) => {
    setStep({ kind: 'installing', filePath });
    try {
      const reply = await installCatalogEntry({
        gameId,
        instanceId,
        entryId: entry.id,
        ...options,
        allowMissingFrameworks: false,
        dryRun: false,
        filePath,
      });
      if (reply.state === 'needs_checksum') {
        setStep({ kind: 'checksum', filePath, fileName: reply.fileName, options });
      } else if (reply.state === 'wrong_file_name') {
        setStep({ kind: 'wrong-name', filePath, fileName: reply.fileName, options });
      } else {
        const warnings = 'warnings' in reply ? reply.warnings : [];
        if (reply.state === 'placed' && warnings.length === 0) {
          // Nothing left to say: the app's own toast says it, and the dialog gets out of the way.
          showToast(`Installed ${entry.name}.`);
          onInstalled();
          onOpenChange(false);
          return;
        }
        setStep({ kind: 'done', reply, warnings });
        onInstalled();
      }
    } catch (error) {
      const message = formatError(error);
      if (isGamesError(error) && error.coreCode === COMPATIBILITY_REFUSAL && !options.ignoreCompatibility) {
        setStep({ kind: 'compatibility', filePath, message, options });
      } else {
        setStep({ kind: 'error', message, filePath });
      }
    }
  };

  const choose = async () => {
    const picked = await pickOpenFile('Choose the downloaded file', ['zip', '7z', 'rar']);
    if (!picked) return;
    await run(picked, { installAnyway: false, confirmNoChecksum: false });
  };

  // The same install as choosing the file, because that is what it is: the path the look found.
  const installFound = async (file: ManualDownloadFound) => {
    setFound(null);
    setLooking(false);
    await run(file.path, { installAnyway: false, confirmNoChecksum: false });
  };

  const busy = step.kind === 'installing';
  const cancelLabel = queuePosition && queuePosition.index < queuePosition.total ? 'Skip' : 'Cancel';

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent data-testid="manual-download-dialog">
        <DialogHeader>
          {queuePosition && (
            <p className="text-xs font-semibold uppercase tracking-wide text-muted-foreground" data-testid="manual-queue-position">
              {queuePosition.index} of {queuePosition.total} to download yourself
            </p>
          )}
          <DialogTitle>Download {entry.name} yourself</DialogTitle>
          <DialogDescription>
            {entry.name} is on {host}, which Agora doesn&apos;t download from. Open the page, download
            the file, then choose it here.
          </DialogDescription>
        </DialogHeader>

        {hint && <p className="text-sm text-muted-foreground">{hint}</p>}

        {!found && (
          <p className="text-sm text-muted-foreground">
            {looking
              ? 'Looking in your Downloads folder…'
              : 'Agora will look for it in your Downloads folder once you open the page.'}
          </p>
        )}

        {found && (
          <div className="rounded-lg border border-border bg-muted/40 p-3 text-sm" data-testid="manual-found">
            <p>Found {found.fileName} in your Downloads folder.</p>
            <Button
              type="button"
              className="mt-2"
              onClick={() => void installFound(found)}
              data-testid="manual-found-install"
            >
              Install
            </Button>
          </div>
        )}

        {step.kind === 'checksum' && (
          <div className="rounded-lg border border-amber-500/60 bg-amber-500/10 p-3 text-sm" data-testid="manual-no-checksum">
            <p>
              {host} doesn&apos;t publish a checksum, so Agora couldn&apos;t check this file. Only
              install a file you downloaded from the page above.
            </p>
          </div>
        )}

        {step.kind === 'wrong-name' && (
          <div className="rounded-lg border border-amber-500/60 bg-amber-500/10 p-3 text-sm" data-testid="manual-wrong-name">
            <p>
              This doesn&apos;t look like {entry.name}&apos;s file. Agora expected a name like{' '}
              {pattern}.
            </p>
          </div>
        )}

        {step.kind === 'error' && (
          <p role="alert" className="rounded-lg border border-destructive/50 bg-destructive/10 p-3 text-sm text-destructive" data-testid="manual-error">
            {step.message}
          </p>
        )}

        {step.kind === 'compatibility' && (
          <div role="alert" className="rounded-lg border border-amber-500/60 bg-amber-500/10 p-3 text-sm" data-testid="manual-compatibility">
            <p>{step.message}</p>
            <p>{COMPATIBILITY_WARNING}</p>
          </div>
        )}

        {step.kind === 'done' && (
          <div role="status" className="rounded-lg border border-border bg-muted/40 p-3 text-sm" data-testid="manual-installed">
            <p>
              {step.reply.state === 'already_installed'
                ? `${entry.name} is already in this instance. Nothing changed.`
                : step.reply.state === 'needs_installer'
                  ? `${entry.name} is in your library. Its installer has questions to answer.`
                  : `Installed ${entry.name}.`}
            </p>
            {step.warnings.map((warning) => <p key={warning}>{warning}</p>)}
          </div>
        )}

        <DialogFooter className="flex flex-row flex-wrap items-center justify-between gap-2 sm:justify-between">
          <Button
            type="button"
            variant="outline"
            onClick={() => {
              setLooking(true);
              void openExternalUrl(pageUrl);
            }}
            data-testid="manual-open-page"
          >
            Open page
          </Button>
          {step.kind === 'checksum' ? (
            <div className="ml-auto flex min-w-0 flex-1 flex-wrap items-center justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                {cancelLabel}
              </Button>
              <Button
                type="button"
                onClick={() => void run(step.filePath, { ...step.options, installAnyway, confirmNoChecksum: true })}
                data-testid="manual-install"
              >
                Install
              </Button>
            </div>
          ) : step.kind === 'wrong-name' ? (
            <div className="ml-auto flex min-w-0 flex-1 flex-wrap items-center justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                {cancelLabel}
              </Button>
              <Button
                type="button"
                onClick={() =>
                  void run(step.filePath, { ...step.options, installAnyway: true, confirmNoChecksum: true })
                }
                data-testid="manual-install-anyway"
              >
                Install anyway
              </Button>
            </div>
          ) : step.kind === 'compatibility' ? (
            <Button
              type="button"
              className="ml-auto"
              onClick={() => void run(step.filePath, { ...step.options, ignoreCompatibility: true })}
            >
              Install anyway
            </Button>
          ) : step.kind === 'done' ? (
            <Button type="button" className="ml-auto" onClick={() => onOpenChange(false)}>
              Close
            </Button>
          ) : (
            <div className="ml-auto flex min-w-0 flex-1 flex-wrap items-center justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)} disabled={busy}>
                {cancelLabel}
              </Button>
              <Button
                type="button"
                onClick={() => void choose()}
                disabled={busy || !pageUrl}
                data-testid="manual-choose-file"
              >
                {busy ? 'Checking…' : 'Choose file…'}
              </Button>
            </div>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
