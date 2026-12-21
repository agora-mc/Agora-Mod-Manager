import { useId, useState, type ComponentType } from 'react';
import {
  AlertTriangle,
  Bug,
  ChevronDown,
  CodeXml,
  Eye,
  FilePlus2,
  FolderOpen,
  Gamepad2,
  Globe,
  History,
  Package,
  PackagePlus,
  Puzzle,
  Rocket,
  ShieldCheck,
  SlidersHorizontal,
  Stethoscope,
  Store,
} from 'lucide-react';
import { Button } from '@/components/ui/button';
import type { CapabilityDescription, InstallPreview } from './types';

/**
 * The one consent panel used by every install path: a package from a file, a
 * publisher-hosted update, and an official plugin from the signed catalog.
 *
 * It lists only what the package asks for and never decides for the user. The
 * caller supplies the confirm action, which is what actually repeats the
 * install with consent.
 *
 * Compact by default: every permission the set asks for is a short chip, so
 * nothing is left out, and "More info" opens the full sentences, licence,
 * source and hosts for each package. Warnings and the code question are never
 * folded away, because they are what the answer turns on.
 */

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function stringArray(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string') : [];
}

function isCapabilityDescription(value: unknown): value is CapabilityDescription {
  return (
    isRecord(value) &&
    typeof value.name === 'string' &&
    typeof value.summary === 'string' &&
    typeof value.isMutating === 'boolean'
  );
}

function isInstallPreview(value: unknown): value is InstallPreview {
  return isRecord(value) && isRecord(value.manifest);
}

/** Whether the prompt has to ask this package's code question. */
function asksAboutCode(preview: InstallPreview): boolean {
  return preview.runsCode === true && (preview.codeChanged ?? !preview.replacesVersion);
}

function capabilityList(value: unknown): CapabilityDescription[] {
  return Array.isArray(value) ? value.filter(isCapabilityDescription) : [];
}

function networkHosts(preview: InstallPreview): string[] {
  const network: unknown = preview.manifest?.network;
  return isRecord(network) ? stringArray(network.hosts) : [];
}

function packageName(preview: InstallPreview): string {
  return typeof preview.manifest?.name === 'string' ? preview.manifest.name : 'Plugin';
}

function packageVersion(preview: InstallPreview): string {
  return typeof preview.manifest?.version === 'string' ? preview.manifest.version : 'unknown version';
}

/** The author's sentence on what its code is for, when one is given. */
function withoutCode(preview: InstallPreview): string | null {
  const value = preview.manifest?.withoutCode;
  return typeof value === 'string' && value.trim() !== '' ? value : null;
}

/**
 * Short chip labels for the capabilities in `agora-plugin-api`'s `Capability`.
 * The full sentence (`summary`, from core) is the chip's tooltip and is listed
 * under "More info". A capability this build has no label for shows its
 * summary, so a new one is never silently dropped from the prompt.
 */
const CAPABILITY_CHIPS: Record<string, { label: string; icon: ComponentType<{ className?: string }> }> = {
  'instance:read': { label: 'See instances', icon: Eye },
  'instance:write': { label: 'Change instance settings', icon: SlidersHorizontal },
  'content:read': { label: 'See installed content', icon: Package },
  'content:write': { label: 'Install and toggle content', icon: PackagePlus },
  'launch:read': { label: 'See launch history', icon: History },
  'launch:prepare': { label: 'Run pre-launch checks', icon: Rocket },
  'diagnostics:publish': { label: 'Report problems', icon: Stethoscope },
  network: { label: 'Internet', icon: Globe },
  'content:provide': { label: 'Offer content in Browse', icon: Store },
  'game:define': { label: 'Define games', icon: Gamepad2 },
  'crash:contribute': { label: 'Help diagnose crashes', icon: Bug },
  'game:read': { label: 'Read game files', icon: FolderOpen },
  'game:write': { label: 'Add files to games', icon: FilePlus2 },
};

function hostsText(hosts: string[]): string {
  if (hosts.includes('*')) return 'any website';
  return hosts.join(', ');
}

interface Chip {
  key: string;
  label: string;
  title: string;
  icon: ComponentType<{ className?: string }>;
  warn: boolean;
}

/**
 * One chip per capability across the whole set (the package and everything it
 * also installs), since one answer grants them all. Hosts ride on the Internet
 * chip; "any website" is a warning in itself.
 */
function permissionChips(set: InstallPreview[]): Chip[] {
  const chips = new Map<string, Chip>();
  const hosts = new Set<string>();
  for (const item of set) {
    for (const host of networkHosts(item)) hosts.add(host);
    for (const capability of [
      ...capabilityList(item.requiredCapabilities),
      ...capabilityList(item.optionalCapabilities),
    ]) {
      const known = CAPABILITY_CHIPS[capability.name];
      const existing = chips.get(capability.name);
      chips.set(capability.name, {
        key: capability.name,
        label: known?.label ?? capability.summary,
        title: capability.summary,
        icon: known?.icon ?? Puzzle,
        warn: capability.isMutating || existing?.warn === true,
      });
    }
  }
  const hostList = [...hosts];
  if (hostList.length > 0 || chips.has('network')) {
    const anyWebsite = hostList.includes('*');
    let label = 'Internet';
    if (anyWebsite) label = 'Any website';
    else if (hostList.length > 2) label = `Internet: ${hostList.length} sites`;
    else if (hostList.length > 0) label = `Internet: ${hostList.join(', ')}`;
    chips.set('network', {
      key: 'network',
      label,
      title: hostList.length > 0 ? `It may contact: ${hostsText(hostList)}` : chips.get('network')?.title ?? '',
      icon: Globe,
      warn: anyWebsite,
    });
  }
  return [...chips.values()];
}

function PermissionChip({ chip }: { chip: Chip }) {
  const Icon = chip.icon;
  return (
    <li
      title={chip.title}
      className={
        chip.warn
          ? 'inline-flex items-center gap-1 rounded-full border border-amber-500/40 bg-amber-500/10 px-2 py-0.5 text-xs text-amber-800 dark:text-amber-300'
          : 'inline-flex items-center gap-1 rounded-full border border-border bg-background/60 px-2 py-0.5 text-xs'
      }
    >
      <Icon className="h-3.5 w-3.5 shrink-0 opacity-80" aria-hidden />
      {chip.label}
    </li>
  );
}

function CapabilityItems({ capabilities }: { capabilities: CapabilityDescription[] }) {
  return (
    <ul className="mt-1 space-y-1 text-sm text-muted-foreground">
      {capabilities.map((capability) => (
        <li key={capability.name}>
          {capability.summary}
          {capability.isMutating ? (
            <span className="ml-1 text-amber-600 dark:text-amber-400">(makes changes)</span>
          ) : null}
        </li>
      ))}
    </ul>
  );
}

/** Everything about one package, in full: shown under "More info". */
function PackageDetails({
  preview,
  neededBy,
  development,
}: {
  preview: InstallPreview;
  /** The package this one is installed for; `null` for the package itself. */
  neededBy: string | null;
  development: boolean;
}) {
  const required = capabilityList(preview.requiredCapabilities);
  const optional = capabilityList(preview.optionalCapabilities);
  const hosts = networkHosts(preview);
  const license = typeof preview.manifest?.license === 'string' ? preview.manifest.license : 'Unknown license';
  const source = typeof preview.manifest?.source === 'string' ? preview.manifest.source : null;
  return (
    <div className="space-y-2" data-testid={neededBy ? 'also-installs' : 'package-details'}>
      <div className="text-sm font-medium">
        {packageName(preview)} {packageVersion(preview)}
      </div>
      {neededBy && typeof preview.manifest?.description === 'string' ? (
        <p className="text-sm text-muted-foreground">{preview.manifest.description}</p>
      ) : null}
      <p className="break-all text-xs text-muted-foreground">
        {license}
        {source ? ` · ${source}` : ' · no source link given'}
        {development && !neededBy ? ' · loaded from a folder you are editing' : ''}
      </p>
      {required.length > 0 ? (
        <div>
          <div className="text-sm font-medium">It needs permission to:</div>
          <CapabilityItems capabilities={required} />
        </div>
      ) : null}
      {/*
        Optional capabilities are granted too — the plugin simply copes if they
        are missing in some future build. Listing only the required ones told
        the user "it asks for no permissions" while handing over the optional
        ones, which is the one sentence this dialog must never get wrong.
      */}
      {optional.length > 0 ? (
        <div>
          <div className="text-sm font-medium">It will also use, if allowed:</div>
          <CapabilityItems capabilities={optional} />
        </div>
      ) : null}
      {required.length === 0 && optional.length === 0 ? (
        <p className="text-sm text-muted-foreground">It asks for no permissions.</p>
      ) : null}
      {hosts.length > 0 ? (
        <p className="text-sm text-muted-foreground">It may contact: {hostsText(hosts)}</p>
      ) : null}
    </div>
  );
}

/**
 * The code question for one package. One answer covers every package in the
 * prompt, so this only explains what that package loses if the answer is no.
 */
function CodeQuestion({ preview }: { preview: InstallPreview }) {
  const name = packageName(preview);
  const official = preview.official === true;
  const missing = withoutCode(preview);
  let withoutItsCode = `Without its code, ${name} will be missing the features its code provides.`;
  if (missing) {
    // A community plugin's claim stays in its own words, never in Agora's voice.
    withoutItsCode = official
      ? `Without its code: ${missing}`
      : `Without its code, ${name} will be missing features. The plugin says: “${missing}”`;
  }
  return (
    <div data-testid="code-question">
      <p className="text-sm font-medium">{name} runs code</p>
      {official ? (
        <p className="text-sm">Official Agora plugin: allowing its code is recommended.</p>
      ) : null}
      <p className="text-sm text-muted-foreground">{withoutItsCode}</p>
    </div>
  );
}

export function InstallPrompt({
  preview,
  development,
  busy,
  confirmLabel = 'Install',
  busyLabel = 'Installing…',
  onCancel,
  onConfirm,
}: {
  preview: InstallPreview;
  development: boolean;
  busy: boolean;
  confirmLabel?: string;
  busyLabel?: string;
  onCancel: () => void;
  /** `allowCode` is the answer to "<name> runs code. Allow it?"; `false` when not asked. */
  onConfirm: (allowCode: boolean) => void;
}) {
  const [showDetails, setShowDetails] = useState(false);
  const detailsId = useId();
  const unsupportedCapabilities = stringArray(preview.unsupportedCapabilities);
  const alsoInstalls = Array.isArray(preview.alsoInstalls)
    ? preview.alsoInstalls.filter(isInstallPreview)
    : [];
  // Coerced: an older backend that predates this field would otherwise put
  // `undefined` where a list is expected, in a component whose whole job is
  // telling the user what they are agreeing to.
  const newlyRequested = Array.isArray(preview.addedCapabilities)
    ? stringArray(preview.addedCapabilities)
    : [];
  const newHosts = Array.isArray(preview.addedHosts) ? stringArray(preview.addedHosts) : [];
  const manifestName = packageName(preview);
  const manifestDescription =
    typeof preview.manifest?.description === 'string'
      ? preview.manifest.description
      : 'No description given.';
  const manifestNetwork = networkHosts(preview);
  const blocked = unsupportedCapabilities.length > 0;
  // Asked when the code is new to this person: a first install, an update that
  // brings code, changed code, or code from a different publisher. An update
  // that keeps the same code keeps the answer already given. A dependency that
  // runs code is asked about the same way.
  const targetAsksAboutCode = asksAboutCode(preview);
  const codeQuestions = [
    ...(targetAsksAboutCode ? [preview] : []),
    ...alsoInstalls.filter((extra) => asksAboutCode(extra)),
  ];
  const needsCodeAnswer = codeQuestions.length > 0;
  // Every package in an official set was signed for by the catalog. One is
  // enough to say which answer Agora recommends.
  const officialInSet =
    preview.official === true || alsoInstalls.some((extra) => extra.official === true);
  const officialRunsCode = codeQuestions.some((question) => question.official === true);
  const chips = permissionChips([preview, ...alsoInstalls]);
  const definesGame = chips.some((chip) => chip.key === 'game:define');
  const HeaderIcon = definesGame ? Gamepad2 : Puzzle;

  return (
    <div
      className="overflow-hidden rounded-xl border border-primary/25 bg-gradient-to-br from-primary/10 via-card to-card p-4 shadow-sm"
      data-testid="install-prompt"
    >
      <div className="flex items-start gap-3">
        <div
          className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg bg-primary/15 text-primary ring-1 ring-primary/25"
          aria-hidden
        >
          <HeaderIcon className="h-5 w-5" />
        </div>
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
            <div className="font-semibold">
              {manifestName} {packageVersion(preview)}
            </div>
            {/* This package's own standing: an official dependency does not make it official. */}
            {preview.official === true ? (
              <span className="inline-flex items-center gap-1 rounded-full bg-primary/15 px-2 py-0.5 text-xs font-medium text-primary">
                <ShieldCheck className="h-3.5 w-3.5" aria-hidden />
                Official
              </span>
            ) : null}
          </div>
          <p className="text-sm text-muted-foreground">{manifestDescription}</p>
        </div>
      </div>

      {preview.replacesVersion ? (
        <p className="mt-3 text-sm">
          This replaces version {preview.replacesVersion}.
          {preview.migratesData
            ? ' It changes how it stores data — Agora will keep a copy of the old data first.'
            : ''}
        </p>
      ) : null}

      {preview.publisherChanged === true ? (
        <p className="mt-3 flex items-start gap-2 text-sm text-amber-700 dark:text-amber-400">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
          This update is signed by a different publisher than the one you installed. Only
          continue if you got it from somewhere you trust.
        </p>
      ) : null}

      {/*
        On an update the full permission list is not the decision — the user
        already agreed to most of it. Naming only what is new is what makes a
        release that starts asking for more impossible to skim past.
      */}
      {preview.replacesVersion && (newlyRequested.length > 0 || newHosts.length > 0) ? (
        <p className="mt-2 flex items-start gap-2 text-sm text-amber-700 dark:text-amber-400">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
          This version asks for something it did not have before:{' '}
          {[...newlyRequested, ...newHosts.map((host) => `contact ${host}`)].join(', ')}.
        </p>
      ) : null}

      {alsoInstalls.length > 0 ? (
        <div className="mt-3 space-y-1">
          {alsoInstalls.map((extra) => (
            <p
              key={`${extra.manifest?.id ?? packageName(extra)}-${packageVersion(extra)}`}
              className="flex flex-wrap items-center gap-x-2 text-sm"
            >
              <PackagePlus className="h-4 w-4 shrink-0 text-primary" aria-hidden />
              <span className="font-medium">
                Also installs {packageName(extra)} {packageVersion(extra)}
              </span>
              <span className="text-xs text-muted-foreground">Needed by {manifestName}</span>
            </p>
          ))}
        </div>
      ) : null}

      <div className="mt-3">
        {chips.length > 0 ? (
          <>
            <div className="text-xs font-medium text-muted-foreground">Needs permission to</div>
            <ul className="mt-1 flex flex-wrap gap-1.5" aria-label="Needs permission to">
              {chips.map((chip) => (
                <PermissionChip key={chip.key} chip={chip} />
              ))}
            </ul>
          </>
        ) : (
          <p className="text-sm text-muted-foreground">Asks for no permissions.</p>
        )}
      </div>

      {preview.needsReducedSecurity === true ? (
        <p className="mt-3 flex items-start gap-2 text-sm text-amber-700 dark:text-amber-400">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
          This plugin can reach{' '}
          {manifestNetwork.includes('*') ? 'any website' : `${manifestNetwork.length} websites`}, so
          Agora cannot tell you in advance where your data goes. It installs only with Reduced
          security mode turned on in Settings.
        </p>
      ) : null}

      {blocked ? (
        <p className="mt-3 flex items-start gap-2 text-sm text-destructive">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
          This plugin needs something this version of Agora does not provide:{' '}
          {unsupportedCapabilities.join(', ')}. Check for an Agora update.
        </p>
      ) : null}

      {needsCodeAnswer ? (
        <div className="mt-3 flex gap-2.5 rounded-lg border border-primary/30 bg-primary/5 p-3">
          <CodeXml className="mt-0.5 h-4 w-4 shrink-0 text-primary" aria-hidden />
          <div className="min-w-0 space-y-2">
            {codeQuestions.map((question) => (
              <CodeQuestion
                key={`${question.manifest?.id ?? packageName(question)}-${packageVersion(question)}`}
                preview={question}
              />
            ))}
            <p className="text-xs text-muted-foreground">You can allow it later in Settings &gt; Plugins.</p>
          </div>
        </div>
      ) : null}

      <button
        type="button"
        onClick={() => setShowDetails((open) => !open)}
        aria-expanded={showDetails}
        aria-controls={detailsId}
        className="mt-3 inline-flex items-center gap-1 text-xs font-medium text-muted-foreground hover:text-foreground"
      >
        <ChevronDown
          className={`h-3.5 w-3.5 transition-transform ${showDetails ? 'rotate-180' : ''}`}
          aria-hidden
        />
        {showDetails ? 'Less info' : 'More info'}
      </button>
      {showDetails ? (
        <div id={detailsId} className="mt-2 space-y-3 rounded-lg border border-border bg-background/60 p-3">
          <PackageDetails preview={preview} neededBy={null} development={development} />
          {alsoInstalls.map((extra) => (
            <div
              key={`${extra.manifest?.id ?? packageName(extra)}-${packageVersion(extra)}`}
              className="border-t border-border pt-3"
            >
              <PackageDetails preview={extra} neededBy={manifestName} development={development} />
            </div>
          ))}
        </div>
      ) : null}

      {/*
        The buttons wrap rather than widening the card. Three labels this long at the app's 150%
        text size are wider than a 1280x800 window's content area, and a row that cannot wrap puts
        Cancel off the right edge - the consent prompt for the Skyrim add-on was unanswerable.
      */}
      <div className="mt-4 flex flex-wrap gap-2" data-testid="install-prompt-actions">
        <Button size="sm" onClick={() => onConfirm(needsCodeAnswer)} disabled={busy || blocked}>
          {busy
            ? busyLabel
            : needsCodeAnswer
              ? `${confirmLabel} and allow code${officialRunsCode ? ' (recommended)' : ''}`
              : confirmLabel}
        </Button>
        {needsCodeAnswer ? (
          <Button
            size="sm"
            variant={officialInSet ? 'outline' : 'secondary'}
            onClick={() => onConfirm(false)}
            disabled={busy || blocked}
          >
            {confirmLabel} without running code
          </Button>
        ) : null}
        <Button size="sm" variant="ghost" onClick={onCancel} disabled={busy}>
          Cancel
        </Button>
      </div>
    </div>
  );
}
