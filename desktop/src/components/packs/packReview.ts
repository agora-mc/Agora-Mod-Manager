/**
 * Pure helpers for the pack review (MASTER_SPEC §34.7): the summary line, the
 * change groups, what each option of a question is called, and each issue in
 * plain words. Nothing here decides whether a plan may be applied: that is the
 * planner's `applicable`, read as it is.
 */

import type {
  ContentIdentity,
  PackChange,
  PackChoices,
  PackDecision,
  PackIssue,
  PackMember,
  PackPathVersion,
  PackPlanPreview,
  PackPlanRequest,
} from '@/lib/tauri';

export type ChangeGroupId = 'mods' | 'resourcepacks' | 'shaders' | 'datapacks' | 'files';

export interface ChangeGroup {
  id: ChangeGroupId;
  label: string;
  changes: PackChange[];
}

const GROUP_LABELS: Record<ChangeGroupId, string> = {
  mods: 'Mods',
  resourcepacks: 'Resource packs',
  shaders: 'Shaders',
  datapacks: 'Data packs',
  files: 'Files (configs, scripts and the rest)',
};

export function groupLabel(id: ChangeGroupId): string {
  return GROUP_LABELS[id];
}

const GROUP_ORDER: ChangeGroupId[] = ['mods', 'resourcepacks', 'shaders', 'datapacks', 'files'];

/** Which group a path belongs to, from its folder. Case-insensitive, like the game's own folders on Windows. */
export function groupOf(path: string): ChangeGroupId {
  const lower = path.toLowerCase();
  if (lower.startsWith('mods/')) return 'mods';
  if (lower.startsWith('resourcepacks/')) return 'resourcepacks';
  if (lower.startsWith('shaderpacks/')) return 'shaders';
  if (lower.startsWith('datapacks/') || /^saves\/[^/]+\/datapacks\//.test(lower)) return 'datapacks';
  return 'files';
}

/** The changes, grouped by kind, in a fixed order; empty groups are left out. */
export function groupChanges(changes: readonly PackChange[]): ChangeGroup[] {
  const byGroup = new Map<ChangeGroupId, PackChange[]>();
  for (const change of changes) {
    const id = groupOf(change.path);
    const list = byGroup.get(id) ?? [];
    list.push(change);
    byGroup.set(id, list);
  }
  return GROUP_ORDER.filter((id) => byGroup.has(id)).map((id) => ({
    id,
    label: GROUP_LABELS[id],
    changes: byGroup.get(id) ?? [],
  }));
}

/** The file name a row shows, with a trailing `.disabled` kept: the player should see it is off. */
export function fileName(path: string): string {
  const parts = path.split('/');
  return parts[parts.length - 1] || path;
}

function plural(count: number, one: string, many = `${one}s`): string {
  return `${count} ${count === 1 ? one : many}`;
}

/** Decisions the player must answer before the plan can apply: the ones with no default. */
export function openQuestions(plan: PackPlanPreview, choices: PackChoices): PackDecision[] {
  return plan.decisions.filter((decision) => {
    switch (decision.kind) {
      case 'sameMod':
        return !(choices.sameMod ?? []).some(
          (answer) => sameIdentity(answer.first, decision.first) && sameIdentity(answer.second, decision.second),
        );
      case 'localArchive':
        return decision.selected === null;
      case 'packPinMismatch':
        return decision.selected === null;
      default:
        return false;
    }
  });
}

/**
 * "Adds 14 mods, updates 3, removes 2 · 5 other files · 2 questions". The counts are
 * of the plan as answered so far, so they move as the player answers.
 */
export function summaryLine(plan: PackPlanPreview, choices: PackChoices): string {
  if (plan.alreadyInstalled) return 'This pack is already installed at this version. Nothing would change.';
  const mods = plan.changes.filter((change) => groupOf(change.path) === 'mods');
  const others = plan.changes.length - mods.length;
  const count = (kind: PackChange['change']) => mods.filter((change) => change.change === kind).length;
  const modParts: string[] = [];
  if (count('added') > 0) modParts.push(`adds ${plural(count('added'), 'mod')}`);
  if (count('updated') > 0) modParts.push(`updates ${count('updated')}`);
  if (count('removed') > 0) modParts.push(`removes ${count('removed')}`);
  const parts: string[] = [];
  if (modParts.length > 0) {
    const first = modParts.join(', ');
    parts.push(first.charAt(0).toUpperCase() + first.slice(1));
  }
  if (others > 0) parts.push(modParts.length > 0 ? plural(others, 'other file') : plural(others, 'file'));
  if (parts.length === 0) parts.push('No game files change');
  const questions = openQuestions(plan, choices).length;
  if (questions > 0) parts.push(plural(questions, 'question'));
  return parts.join(' · ');
}

export function sameIdentity(left: ContentIdentity, right: ContentIdentity): boolean {
  return JSON.stringify(left) === JSON.stringify(right);
}

/** A content identity in words: the project's id, or the start of a file's hash. */
export function identityName(identity: ContentIdentity): string {
  if ('project' in identity) return identity.project;
  if ('provider_project' in identity) {
    return `${identity.provider_project.project} (${identity.provider_project.provider})`;
  }
  return `an unnamed file (${identity.sha256.slice(0, 8)})`;
}

/** What a version or file option is called in the review, from where it comes from. */
export function optionLabel(
  option: string | null,
  decision: { installed: string | null; incoming: string | null; default: string | null },
  kind: 'version' | 'file',
): string {
  const current = option === decision.default ? ' (current choice)' : '';
  if (option === null) {
    return (decision.installed === null ? 'Leave it out' : 'Remove it') + current;
  }
  if (option === decision.installed) {
    return (kind === 'file' ? 'Keep mine' : 'Keep the installed one') + current;
  }
  if (option === decision.incoming) return "Use the pack's" + current;
  return `The version ${option.slice(0, 8)}` + current;
}

export function pathVersionLabel(option: PackPathVersion | null): string {
  return option === null ? 'Neither' : identityName(option.identity);
}

/** A member's name, version and what it was made for, as the Packs cards show them. */
export function memberTitle(member: PackMember): string {
  return member.source.display_name || member.source.project || member.member_id;
}

export function memberVersion(member: PackMember): string | null {
  return member.revision.version_number ?? member.revision.version_id ?? null;
}

export function pinsText(pins: { minecraft: string | null; loader: string | null; loader_version: string | null }): string | null {
  const loader = pins.loader ? `${capitalize(pins.loader)}${pins.loader_version ? ` ${pins.loader_version}` : ''}` : null;
  const parts = [pins.minecraft ? `Minecraft ${pins.minecraft}` : null, loader].filter(Boolean);
  return parts.length > 0 ? parts.join(' · ') : null;
}

function capitalize(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

export type IssueSeverity = 'blocks' | 'warning' | 'note';

/**
 * How the review shows an issue. 'blocks' is what keeps the planner's `applicable` false (or
 * needs Apply anyway): a broken dependency or pin, a break whose range holds, missing files,
 * nothing selected, a blocked move. 'warning' does not stop the change but may stop the game.
 * The rest are notes.
 */
export function issueSeverity(issue: PackIssue): IssueSeverity {
  switch (issue.kind) {
    case 'nothingSelected':
    case 'packPinNotMet':
    case 'requiredDependency':
    case 'declaredIncompatibility':
    case 'missingBytes':
    case 'missingOverride':
    case 'migrationBlocker':
    case 'migrationUnavailable':
      return 'blocks';
    case 'adaptationUnavailable':
    case 'unverifiableIncompatibility':
      return 'warning';
    case 'versionDifference':
    case 'cannotVerify':
    case 'adaptationUnknown':
    case 'retainedDependency':
    case 'providedIdCollision':
      return 'note';
  }
}

/** One issue in plain words. */
export function issueText(issue: PackIssue): string {
  switch (issue.kind) {
    case 'nothingSelected':
      return `With these choices, ${issue.packName} would install nothing.`;
    case 'versionDifference':
      return `${identityName(issue.identity)}: the installed version and the pack's differ. Choose one above.`;
    case 'packPinNotMet':
      return issue.path
        ? `${fileName(issue.path)} must be ${issue.expected} for this pack, and would be ${issue.actual ?? 'missing'}.`
        : `This pack needs ${issue.expected}, and the instance has ${issue.actual ?? 'none'}.`;
    case 'adaptationUnavailable':
      return `${fileName(issue.path)} has no build for this instance's version, so it is left out. ${issue.reason}`;
    case 'adaptationUnknown':
      return `${fileName(issue.path)} cannot be checked for this version and is used as it is. ${issue.reason}`;
    case 'migrationBlocker':
      return issue.path ? `${fileName(issue.path)} stops the move: ${issue.reason}` : `The move is blocked: ${issue.reason}`;
    case 'migrationUnavailable':
      return `The instance cannot be moved to the pack's version: ${issue.reason}`;
    case 'requiredDependency':
      return issue.wrongVersion
        ? `${fileName(issue.path)} needs a different version of ${issue.dependency}.`
        : `${fileName(issue.path)} needs ${issue.dependency}, which would not be installed.`;
    case 'declaredIncompatibility':
      return `${fileName(issue.path)} says it does not work with ${issue.incompatible}.`;
    case 'unverifiableIncompatibility':
      return `${fileName(issue.path)} says it breaks some versions of ${issue.incompatible}. Agora can't tell whether yours is one of them.`;
    case 'cannotVerify':
      return issue.dependency
        ? `Agora cannot check whether ${fileName(issue.path)} gets the ${issue.dependency} it needs.`
        : `Agora cannot read what ${fileName(issue.path)} needs.`;
    case 'retainedDependency':
      return `${fileName(issue.path)} stays because ${fileName(issue.requiredBy)} needs ${issue.dependency}.`;
    case 'providedIdCollision':
      return `"${issue.id}" is provided by more than one mod (${issue.identities.map(identityName).join(', ')}). This does not stop the change.`;
    case 'missingBytes':
      return `The file for ${fileName(issue.path)} is no longer where the review found it. Review the change again.`;
    case 'missingOverride':
      return `The version you chose for ${identityName(issue.identity)} (${issue.versionId}) is not in this pack.`;
  }
}

// ── Building answers ─────────────────────────────────────────────────────────
// Each helper returns a new PackChoices with one answer set, replacing any
// earlier answer to the same question. The whole set is sent on every replan.

export function withVersion(choices: PackChoices, identity: ContentIdentity, sha256: string | null): PackChoices {
  const versions = (choices.versions ?? []).filter((answer) => !sameIdentity(answer.identity, identity));
  return { ...choices, versions: [...versions, { identity, sha256 }] };
}

export function withFile(choices: PackChoices, path: string, sha256: string | null): PackChoices {
  const files = (choices.files ?? []).filter((answer) => answer.path !== path);
  return { ...choices, files: [...files, { path, sha256 }] };
}

export function withPath(choices: PackChoices, path: string, version: PackPathVersion | null): PackChoices {
  const paths = (choices.paths ?? []).filter((answer) => answer.path !== path);
  return { ...choices, paths: [...paths, { path, version }] };
}

export function withSameMod(
  choices: PackChoices,
  first: ContentIdentity,
  second: ContentIdentity,
  same: boolean,
): PackChoices {
  const sameMod = (choices.sameMod ?? []).filter(
    (answer) => !(sameIdentity(answer.first, first) && sameIdentity(answer.second, second)),
  );
  return { ...choices, sameMod: [...sameMod, { first, second, same }] };
}

export function sameModAnswer(choices: PackChoices, first: ContentIdentity, second: ContentIdentity): boolean | null {
  const answer = (choices.sameMod ?? []).find(
    (entry) => sameIdentity(entry.first, first) && sameIdentity(entry.second, second),
  );
  return answer ? answer.same : null;
}

type VersionDecision = Extract<PackDecision, { kind: 'version' }>;
type FileDecision = Extract<PackDecision, { kind: 'file' }>;

/**
 * One answer for every version question: keep what is installed, or take the
 * pack's. A question where that side is not among the options keeps its answer.
 */
export function withAllVersions(choices: PackChoices, decisions: readonly VersionDecision[], side: 'installed' | 'incoming'): PackChoices {
  return decisions.reduce((next, decision) => {
    if (side === 'incoming' && !decision.incomingAvailable) return next;
    const wanted = side === 'installed' ? decision.installed : decision.incoming;
    return decision.options.includes(wanted) ? withVersion(next, decision.identity, wanted) : next;
  }, choices);
}

/** The same, for file questions: keep the player's file, or take the pack's. */
export function withAllFiles(choices: PackChoices, decisions: readonly FileDecision[], side: 'installed' | 'incoming'): PackChoices {
  return decisions.reduce((next, decision) => {
    if (side === 'incoming' && !decision.incomingAvailable) return next;
    const wanted = side === 'installed' ? decision.installed : decision.incoming;
    return decision.options.includes(wanted) ? withFile(next, decision.path, wanted) : next;
  }, choices);
}

// ── Overrides a refused review can be retried with ──────────────────────────

/** The refusals a player may override for one review (`--allow-unverified`, `--while-running`,
 *  `--accept-changed`). */
export interface PackOverrides {
  allowUnverified: boolean;
  allowWhileRunning: boolean;
  acceptChanged: boolean;
}

export const NO_OVERRIDES: PackOverrides = { allowUnverified: false, allowWhileRunning: false, acceptChanged: false };

/** The refusal codes the review offers an override for. */
export const UNVERIFIED_REFUSAL = 'ERR_LOW_SECURITY_DISABLED';
/** A modpack archive from a host its provider did not declare: `allowUnverified` accepts it. */
export const HOST_UNDECLARED_REFUSAL = 'ERR_PROVIDER_ARCHIVE_HOST_UNDECLARED';
export const RUNNING_REFUSAL = 'ERR_INSTANCE_RUNNING';
export const CHANGED_REFUSAL = 'ERR_PROVIDER_PACK_CHANGED';

/** Whether this operation downloads from a content source, so it can take files with no hash. */
export function takesUnverified(request: PackPlanRequest): boolean {
  const kind = request.operation.kind;
  return kind === 'addProvider' || kind === 'addCatalog' || kind === 'updateAll' || kind === 'updateMembers';
}

/** Whether this operation can merge a catalog pack its source has changed since it was reviewed. */
export function takesAcceptChanged(request: PackPlanRequest): boolean {
  return request.operation.kind === 'addCatalog';
}

/** The request with the player's overrides added. An override the operation cannot take is left out. */
export function withOverrides(request: PackPlanRequest, overrides: PackOverrides): PackPlanRequest {
  let next = request;
  if (overrides.allowUnverified && takesUnverified(request)) {
    next = { ...next, operation: { ...next.operation, allowUnverified: true } as PackPlanRequest['operation'] };
  }
  if (overrides.acceptChanged && takesAcceptChanged(request)) {
    next = { ...next, operation: { ...next.operation, acceptChanged: true } as PackPlanRequest['operation'] };
  }
  if (overrides.allowWhileRunning) next = { ...next, allowWhileRunning: true };
  return next;
}
