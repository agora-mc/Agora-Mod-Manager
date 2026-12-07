/**
 * IPC wrappers for the instances slice (the game instance list, an instance's page, its
 * checks and launch). Every reply is checked against the shape the backend documents, so a missing
 * answer is an error here, never "no instances".
 */

import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { isGamesError } from '../shared/types';

export type DeploymentMode = 'virtual' | 'links' | 'copies';
/** `auto` is the game's default, with any step down announced. A reply reads it as `null`. */
export type DeploymentChoice = DeploymentMode | 'auto';
export type BaseMode = 'linked' | 'copied';

/** What the page may offer for this game and instance. */
export interface InstanceCapabilities {
  launch: boolean;
  stop: boolean;
  rename: boolean;
  clone: boolean;
  trash: boolean;
  openFolder: boolean;
  playTime: boolean;
}

export interface InstanceCard {
  instanceId: string;
  gameId: string;
  name: string;
  store: string | null;
  version: string | null;
  pinned: boolean;
  deployment: DeploymentMode | null;
  lastLaunchedAt: string | null;
  /** When the instance was made. Optional: a card from an older backend has none. */
  createdAt?: string | null;
  lastPlayedAt: string | null;
  playTimeMs: number;
  running: boolean;
  capabilities: InstanceCapabilities;
}

export interface InstanceList {
  instances: InstanceCard[];
}

export interface InstanceDetail {
  instanceId: string;
  gameId: string;
  gameName: string;
  name: string;
  pinned: boolean;
  store: string | null;
  version: string | null;
  build: string | null;
  baseId: string | null;
  installId: string | null;
  unpinnedReason: string | null;
  deployment: DeploymentMode | null;
  saves: 'shared' | 'own';
  createdAt: string;
  lastLaunchedAt: string | null;
  lastPlayedAt: string | null;
  playTimeMs: number;
  running: boolean;
  capabilities: InstanceCapabilities;
}

export type FindingKind = 'framework' | 'load_order' | 'tool' | 'base' | 'setting' | 'diagnostic';

export interface CheckFinding {
  kind: FindingKind;
  /** True when this stops a launch unless the user launches anyway. */
  blocks: boolean;
  title: string;
  detail: string;
  why: string;
  repair: string | null;
  /** Present when a base repair would fix this finding. */
  repairBase?: { baseId: string; framework: string; name: string };
}

export interface PassedCheck {
  kind: FindingKind;
  title: string;
  detail: string;
}

export interface InstanceCheck {
  instanceId: string;
  checked: boolean;
  status: 'ok' | 'warnings' | 'findings';
  findings: CheckFinding[];
  /** The checks that ran and passed. Empty means none applied, never that all passed. */
  passed: PassedCheck[];
}

export type LaunchStatus = 'launched' | 'refused' | 'vfs_unavailable' | 'before_launch_needed' | 'before_launch_failed';

/** One tool a launch should run first (MASTER_SPEC §30.12). */
export interface BeforeLaunchNeed {
  tool: string;
  name: string;
  /** `run` runs it before the launch; `ask` offers it first. */
  mode: 'run' | 'ask';
  /** Why the tool is needed, in core's words. */
  reason: string;
}

/** A before-launch run that did not finish. */
export interface BeforeLaunchFailure {
  tool: string;
  name: string;
  message: string;
}

export interface LaunchReply {
  status: LaunchStatus;
  pid: number | null;
  deployment: DeploymentMode | null;
  notice: string | null;
  findings: CheckFinding[];
  reason: string | null;
  next: DeploymentMode | null;
  beforeLaunch: BeforeLaunchNeed[];
  beforeLaunchFailure: BeforeLaunchFailure | null;
}

export interface CreatedInstance {
  instanceId: string;
  name: string;
  base: 'pinned' | 'unpinned';
  reusedBase: boolean;
  baseId: string | null;
  unpinnedReason: string | null;
}

export interface DeletedInstance {
  instanceId: string;
  orphanedBase: string | null;
  /** A deployed game folder Agora could not prove was the instance's, left where it was. */
  leftInPlace: string | null;
  /** The Recently deleted entry it can be restored from. */
  trashEntryId: string | null;
}

export interface RenamedInstance {
  instanceId: string;
  name: string;
}

export interface ClonedInstance {
  instanceId: string;
  name: string;
}

export interface StoppedInstance {
  instanceId: string;
  processesEnded: number;
  playTimeMs: number;
}

/** One entry in Recently deleted. */
export interface DeletedEntry {
  entryId: string;
  instanceId: string;
  gameId: string;
  name: string;
  deletedAt: string;
  expiresAt: string;
  sizeBytes: number;
}

export interface DeletedList {
  entries: DeletedEntry[];
  /** The player's retention window, in days. */
  retentionDays: number;
}

export interface RestoredInstance {
  instanceId: string;
  originalInstanceId: string;
  renamed: boolean;
}

export interface PurgedDeleted {
  purged: number;
  failed: number;
  kept: number;
}

export interface InstanceDeployment {
  instanceId: string;
  deployment: DeploymentMode | null;
}

export interface CreateProgress {
  filesDone: number;
  filesTotal: number;
  bytesHashed: number;
  bytesTotal: number;
}

export interface InstanceExited {
  instanceId: string;
  restoreError: string | null;
}

const CREATE_PROGRESS_EVENT = 'games-instance-create-progress';
const INSTANCE_EXITED_EVENT = 'games-instance-exited';

const DEPLOYMENTS: readonly string[] = ['virtual', 'links', 'copies'];
const LAUNCH_STATUSES: readonly string[] = ['launched', 'refused', 'vfs_unavailable', 'before_launch_needed', 'before_launch_failed'];
const FINDING_KINDS: readonly string[] = ['framework', 'load_order', 'tool', 'base', 'setting', 'diagnostic'];
const CHECK_STATUSES: readonly string[] = ['ok', 'warnings', 'findings'];

/** The sentence a page shows for a rejected command. A rejection that is not ours is said plainly. */
export function gamesErrorMessage(error: unknown): string {
  if (isGamesError(error)) return error.message;
  if (error instanceof Error) return error.message;
  return 'Something went wrong, and Agora did not say what.';
}

/** The code of a rejected command, or null when the rejection is not one of ours. */
export function gamesErrorCode(error: unknown): string | null {
  return isGamesError(error) ? error.code : null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/**
 * What a reply got wrong, naming the field, or null when it is what the page reads. A bare
 * "did not return what the page expects" leaves the next mismatch as hard to find as the first.
 */
type Mismatch = string | null;

/** The first element `each` rejects, named by its position (`findings[0]: kind …`). */
function listMismatch(
  list: unknown[],
  each: (value: unknown) => Mismatch,
  name: string,
): Mismatch {
  for (let index = 0; index < list.length; index += 1) {
    const problem = each(list[index]);
    if (problem !== null) return `${name}[${index}]: ${problem}`;
  }
  return null;
}

function isOptionalString(value: unknown): boolean {
  return value === null || value === undefined || typeof value === 'string';
}

function isDeployment(value: unknown): value is DeploymentMode | null {
  return value === null || (typeof value === 'string' && DEPLOYMENTS.includes(value));
}

function isCapabilities(value: unknown): value is InstanceCapabilities {
  if (!isRecord(value)) return false;
  return ['launch', 'stop', 'rename', 'clone', 'trash', 'openFolder', 'playTime']
    .every((key) => typeof value[key] === 'boolean');
}

function isCard(value: unknown): value is InstanceCard {
  if (!isRecord(value)) return false;
  return typeof value.instanceId === 'string'
    && typeof value.gameId === 'string'
    && typeof value.name === 'string'
    && typeof value.pinned === 'boolean'
    && typeof value.running === 'boolean'
    && typeof value.playTimeMs === 'number'
    && isOptionalString(value.store)
    && isOptionalString(value.version)
    && isOptionalString(value.lastLaunchedAt)
    && isOptionalString(value.createdAt)
    && isOptionalString(value.lastPlayedAt)
    && isDeployment(value.deployment)
    && isCapabilities(value.capabilities);
}

function isDeletedEntry(value: unknown): value is DeletedEntry {
  if (!isRecord(value)) return false;
  return typeof value.entryId === 'string'
    && typeof value.instanceId === 'string'
    && typeof value.gameId === 'string'
    && typeof value.name === 'string'
    && typeof value.deletedAt === 'string'
    && typeof value.expiresAt === 'string'
    && typeof value.sizeBytes === 'number';
}

/** What is wrong with one finding, or null when it is one. */
function findingMismatch(value: unknown): Mismatch {
  if (!isRecord(value)) return 'it is not an object';
  if (typeof value.kind !== 'string') return 'kind is missing or not text';
  if (!FINDING_KINDS.includes(value.kind)) return `kind "${value.kind}" is not one the page knows`;
  if (typeof value.blocks !== 'boolean') return 'blocks is missing or not true/false';
  if (typeof value.title !== 'string') return 'title is missing or not text';
  if (typeof value.detail !== 'string') return 'detail is missing or not text';
  if (typeof value.why !== 'string') return 'why is missing or not text';
  if (!isOptionalString(value.repair)) return 'repair is not text or null';
  return null;
}

function isFinding(value: unknown): value is CheckFinding {
  return findingMismatch(value) === null;
}

/** What is wrong with one passed check, or null when it is one. */
function passedMismatch(value: unknown): Mismatch {
  if (!isRecord(value)) return 'it is not an object';
  if (typeof value.kind !== 'string') return 'kind is missing or not text';
  if (!FINDING_KINDS.includes(value.kind)) return `kind "${value.kind}" is not one the page knows`;
  if (typeof value.title !== 'string') return 'title is missing or not text';
  if (typeof value.detail !== 'string') return 'detail is missing or not text';
  return null;
}

function isBeforeLaunchNeed(value: unknown): value is BeforeLaunchNeed {
  return isRecord(value)
    && typeof value.tool === 'string'
    && typeof value.name === 'string'
    && (value.mode === 'run' || value.mode === 'ask')
    && typeof value.reason === 'string';
}

function isBeforeLaunchFailure(value: unknown): value is BeforeLaunchFailure {
  return isRecord(value)
    && typeof value.tool === 'string'
    && typeof value.name === 'string'
    && typeof value.message === 'string';
}

function isLaunchReply(value: unknown): value is LaunchReply {
  if (!isRecord(value)) return false;
  return typeof value.status === 'string'
    && LAUNCH_STATUSES.includes(value.status)
    && Array.isArray(value.findings)
    && value.findings.every(isFinding)
    && (value.pid === null || typeof value.pid === 'number')
    && isDeployment(value.deployment)
    && isOptionalString(value.notice)
    && isOptionalString(value.reason)
    && isDeployment(value.next)
    && (value.beforeLaunch === undefined
      || (Array.isArray(value.beforeLaunch) && value.beforeLaunch.every(isBeforeLaunchNeed)))
    && (value.beforeLaunchFailure === undefined
      || value.beforeLaunchFailure === null
      || isBeforeLaunchFailure(value.beforeLaunchFailure));
}

function shapeError(command: string, mismatch: Mismatch = null): Error {
  const rejected = mismatch === null ? '' : `: ${mismatch}`;
  return new Error(`${command} did not return what the Instances page expects${rejected}.`);
}

/** The instances of one game. Rejects if the reply is not a list. */
export async function listGameInstances(gameId: string): Promise<InstanceList> {
  const reply: unknown = await invoke<unknown>('games_instance_list', { gameId });
  if (!isRecord(reply) || !Array.isArray(reply.instances) || !reply.instances.every(isCard)) {
    throw shapeError('games_instance_list');
  }
  return reply as unknown as InstanceList;
}

/** One instance, for its page's header. */
export async function getGameInstance(instanceId: string): Promise<InstanceDetail> {
  const reply: unknown = await invoke<unknown>('games_instance_get', { instanceId });
  if (
    !isRecord(reply)
    || typeof reply.instanceId !== 'string'
    || typeof reply.name !== 'string'
    || typeof reply.pinned !== 'boolean'
    || typeof reply.running !== 'boolean'
    || typeof reply.playTimeMs !== 'number'
    || !isOptionalString(reply.lastPlayedAt)
    || !isCapabilities(reply.capabilities)
    || (reply.saves !== 'shared' && reply.saves !== 'own')
  ) {
    throw shapeError('games_instance_get');
  }
  return reply as unknown as InstanceDetail;
}

export async function createGameInstance(
  gameId: string,
  installId: string,
  name: string,
  baseMode: BaseMode,
  deployment: DeploymentChoice = 'auto',
): Promise<CreatedInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_create', {
    gameId,
    installId,
    name,
    baseMode,
    deployment,
  });
  if (!isRecord(reply) || typeof reply.instanceId !== 'string' || typeof reply.name !== 'string') {
    throw shapeError('games_instance_create');
  }
  return reply as unknown as CreatedInstance;
}

export async function deleteGameInstance(instanceId: string, deleteAnyway = false): Promise<DeletedInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_delete', { instanceId, deleteAnyway });
  if (
    !isRecord(reply)
    || typeof reply.instanceId !== 'string'
    || !isOptionalString(reply.orphanedBase)
    || !isOptionalString(reply.leftInPlace)
    || !isOptionalString(reply.trashEntryId)
  ) {
    throw shapeError('games_instance_delete');
  }
  return reply as unknown as DeletedInstance;
}

/** Give an instance a new display name. Its id and folder do not change. */
export async function renameGameInstance(instanceId: string, name: string): Promise<RenamedInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_rename', { instanceId, name });
  if (
    !isRecord(reply)
    || typeof reply.instanceId !== 'string'
    || typeof reply.name !== 'string'
  ) {
    throw shapeError('games_instance_rename');
  }
  return reply as unknown as RenamedInstance;
}

/** Copy an instance's content, plugin order, INIs and settings. Saves only when asked. */
export async function cloneGameInstance(
  instanceId: string,
  name: string,
  copySaves = false,
): Promise<ClonedInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_clone', { instanceId, name, copySaves });
  if (
    !isRecord(reply)
    || typeof reply.instanceId !== 'string'
    || typeof reply.name !== 'string'
  ) {
    throw shapeError('games_instance_clone');
  }
  return reply as unknown as ClonedInstance;
}

/** Stop the game Agora started for an instance, then run the normal session end. */
export async function stopGameInstance(instanceId: string): Promise<StoppedInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_stop', { instanceId });
  if (
    !isRecord(reply)
    || typeof reply.instanceId !== 'string'
    || typeof reply.processesEnded !== 'number'
    || typeof reply.playTimeMs !== 'number'
  ) {
    throw shapeError('games_instance_stop');
  }
  return reply as unknown as StoppedInstance;
}

/** The instances of one game in Recently deleted, newest first. */
export async function listDeletedGameInstances(gameId: string): Promise<DeletedList> {
  const reply: unknown = await invoke<unknown>('games_instance_deleted_list', { gameId });
  if (
    !isRecord(reply)
    || !Array.isArray(reply.entries)
    || !reply.entries.every(isDeletedEntry)
    || typeof reply.retentionDays !== 'number'
  ) {
    throw shapeError('games_instance_deleted_list');
  }
  return reply as unknown as DeletedList;
}

/**
 * Restore a deleted instance. Without a name its original id is used and a taken id is refused
 * (`instance_id_taken`); with a name it comes back under a new id.
 */
export async function restoreDeletedGameInstance(
  entryId: string,
  name?: string,
): Promise<RestoredInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_restore_deleted', {
    entryId,
    name: name ?? null,
  });
  if (
    !isRecord(reply)
    || typeof reply.instanceId !== 'string'
    || typeof reply.originalInstanceId !== 'string'
    || typeof reply.renamed !== 'boolean'
  ) {
    throw shapeError('games_instance_restore_deleted');
  }
  return reply as unknown as RestoredInstance;
}

/**
 * Send one deleted entry to the OS trash, or every entry of `gameId` when no `entryId` is given.
 * Another game's deleted instances are never touched by "all".
 */
export async function purgeDeletedGameInstances(gameId: string, entryId?: string): Promise<PurgedDeleted> {
  const reply: unknown = await invoke<unknown>('games_instance_purge_deleted', {
    gameId,
    entryId: entryId ?? null,
  });
  if (
    !isRecord(reply)
    || typeof reply.purged !== 'number'
    || typeof reply.failed !== 'number'
    || typeof reply.kept !== 'number'
  ) {
    throw shapeError('games_instance_purge_deleted');
  }
  return reply as unknown as PurgedDeleted;
}

/** What is wrong with one instance check reply, or null when it is what the page reads. */
function checkMismatch(reply: unknown): Mismatch {
  if (!isRecord(reply)) return 'the reply is not an object';
  if (typeof reply.instanceId !== 'string') return 'instanceId is missing or not text';
  if (typeof reply.checked !== 'boolean') return 'checked is missing or not true/false';
  if (typeof reply.status !== 'string') return 'status is missing or not text';
  if (!CHECK_STATUSES.includes(reply.status)) {
    return `status "${reply.status}" is not one the page knows`;
  }
  if (!Array.isArray(reply.findings)) return 'findings is missing or not a list';
  const finding = listMismatch(reply.findings, findingMismatch, 'findings');
  if (finding !== null) return finding;
  if (!Array.isArray(reply.passed)) return 'passed is missing or not a list';
  return listMismatch(reply.passed, passedMismatch, 'passed');
}

export async function checkGameInstance(instanceId: string): Promise<InstanceCheck> {
  const reply: unknown = await invoke<unknown>('games_instance_check', { instanceId });
  const mismatch = checkMismatch(reply);
  if (mismatch !== null) throw shapeError('games_instance_check', mismatch);
  return reply as unknown as InstanceCheck;
}

export async function setGameInstanceDeployment(instanceId: string, mode: DeploymentChoice): Promise<InstanceDeployment> {
  const reply: unknown = await invoke<unknown>('games_instance_set_deployment', { instanceId, mode });
  if (!isRecord(reply) || typeof reply.instanceId !== 'string' || !isDeployment(reply.deployment)) {
    throw shapeError('games_instance_set_deployment');
  }
  return reply as unknown as InstanceDeployment;
}

/**
 * Launch an instance. `deployment` runs this launch only; leave it out to use the instance's own
 * choice. Rejects when the launch itself failed. A launch that a check or the virtual file system
 * stopped comes back as a reply whose `status` says so.
 */
export async function launchGameInstance(
  instanceId: string,
  options: {
    launchAnyway: boolean;
    deployment?: DeploymentMode;
    /** How to answer each before-launch tool; leave out to be asked. */
    beforeLaunch?: Record<string, 'run' | 'launch_anyway'>;
    /** Launch without running any before-launch tool. */
    skipBeforeLaunch?: boolean;
    /** Leave alone the files below a folder inside the instance that points somewhere else. */
    skipRedirected?: boolean;
    /** Arm the instance and let the player start it in an external launcher. */
    viaLauncher?: boolean;
    /** Ask Steam to start this run without Agora's mods or loader. */
    withoutMods?: boolean;
    /**
     * The player's answer to "another instance of this game is running". Leaving it out asks: the
     * launch is refused while another instance of the same game is live.
     */
    alongside?: boolean;
  },
): Promise<LaunchReply> {
  const reply: unknown = await invoke<unknown>('games_instance_launch', {
    instanceId,
    options,
  });
  if (!isLaunchReply(reply)) throw shapeError('games_instance_launch');
  return reply;
}

/** What Steam's launch options say for an instance on Linux; `supported` is false elsewhere. */
export interface SteamLaunchInfo {
  supported: boolean;
  appId: string | null;
  expected: string;
  configured: string | null;
  wrapperPresent: boolean;
  files: string[];
  problems: string[];
  sandboxWarning?: string | null;
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === 'string');
}

/** What is wrong with one Steam status reply, or null when it is what the panel reads. */
function steamLaunchInfoMismatch(reply: unknown): Mismatch {
  if (!isRecord(reply)) return 'the reply is not an object';
  if (typeof reply.supported !== 'boolean') return 'supported is missing or not true/false';
  if (!(reply.appId === null || typeof reply.appId === 'string')) {
    return 'appId is missing, not text and not null';
  }
  if (typeof reply.expected !== 'string') return 'expected is missing or not text';
  if (!(reply.configured === null || typeof reply.configured === 'string')) {
    return 'configured is missing, not text and not null';
  }
  if (typeof reply.wrapperPresent !== 'boolean') {
    return 'wrapperPresent is missing or not true/false';
  }
  if (!isStringArray(reply.files)) return 'files is missing or not a list of paths';
  if (!isStringArray(reply.problems)) return 'problems is missing or not a list of text';
  if (reply.sandboxWarning != null && typeof reply.sandboxWarning !== 'string') {
    return 'sandboxWarning is not text or null';
  }
  return null;
}

/** Read Steam's launch options for an instance, read only. Never edits Steam's files. */
export async function getSteamLaunchInfo(instanceId: string): Promise<SteamLaunchInfo> {
  const reply: unknown = await invoke<unknown>('games_instance_steam_status', { instanceId });
  const mismatch = steamLaunchInfoMismatch(reply);
  if (mismatch !== null) throw shapeError('games_instance_steam_status', mismatch);
  return reply as SteamLaunchInfo;
}

/**
 * What the last launch through `agora games wrap` did for an instance, and that run's log entry.
 * Steam throws the game's standard error away, so this is the only place the page can learn that a
 * launch had no mods and why. `at` is null when the wrapper has not run the instance yet, and
 * `supported` is false on every platform the wrapper does not run on.
 */
export interface LastWrapInfo {
  supported: boolean;
  at: string | null;
  /** True while the run has not ended: the wrapper wrote its start and no end yet. */
  startedOnly: boolean;
  modsApplied: boolean;
  mechanism: string;
  note: string | null;
  entry: string | null;
  retry?: WrapLaunchRetry;
}

export interface WrapLaunchRetry {
  reason: 'redirectedFolder' | 'anotherInstanceRunning';
  viaLauncher: boolean;
  alongside: boolean;
  skipRedirected: boolean;
}

function lastWrapMismatch(reply: unknown): Mismatch {
  if (!isRecord(reply)) return 'the reply is not an object';
  if (typeof reply.supported !== 'boolean') return 'supported is missing or not true/false';
  if (!(reply.at === null || typeof reply.at === 'string')) {
    return 'at is missing, not text and not null';
  }
  if (typeof reply.startedOnly !== 'boolean') {
    return 'startedOnly is missing or not true/false';
  }
  if (typeof reply.modsApplied !== 'boolean') {
    return 'modsApplied is missing or not true/false';
  }
  if (typeof reply.mechanism !== 'string') return 'mechanism is missing or not text';
  if (!(reply.note === null || typeof reply.note === 'string')) {
    return 'note is missing, not text and not null';
  }
  if (!(reply.entry === null || typeof reply.entry === 'string')) {
    return 'entry is missing, not text and not null';
  }
  if (reply.retry !== undefined && (
    !isRecord(reply.retry)
    || (reply.retry.reason !== 'redirectedFolder' && reply.retry.reason !== 'anotherInstanceRunning')
    || typeof reply.retry.viaLauncher !== 'boolean'
    || typeof reply.retry.alongside !== 'boolean'
    || typeof reply.retry.skipRedirected !== 'boolean'
  )) return 'retry is invalid';
  return null;
}

/** Read the last wrapper launch for an instance, read only. Never starts anything. */
export async function getLastWrap(instanceId: string): Promise<LastWrapInfo> {
  const reply: unknown = await invoke<unknown>('games_instance_last_wrap', { instanceId });
  const mismatch = lastWrapMismatch(reply);
  if (mismatch !== null) throw shapeError('games_instance_last_wrap', mismatch);
  return reply as LastWrapInfo;
}

export function onCreateProgress(handler: (progress: CreateProgress) => void): Promise<UnlistenFn> {
  return listen<CreateProgress>(CREATE_PROGRESS_EVENT, (event) => handler(event.payload));
}

export function onInstanceExited(handler: (exited: InstanceExited) => void): Promise<UnlistenFn> {
  return listen<InstanceExited>(INSTANCE_EXITED_EVENT, (event) => handler(event.payload));
}

// ---------------------------------------------------------------------------
// An instance's own image ("Set image"), kept by core in the instance's folder.
// ---------------------------------------------------------------------------

function isImageDataUrl(value: unknown): value is string {
  return typeof value === 'string' && value.startsWith('data:image/');
}

/** The instance's image as a data URL, or null when it has none and its tile is generated. */
export async function getGameInstanceIcon(instanceId: string): Promise<string | null> {
  const reply: unknown = await invoke<unknown>('games_instance_icon', { instanceId });
  if (reply === null) return null;
  if (!isImageDataUrl(reply)) throw shapeError('games_instance_icon');
  return reply;
}

/** Copy the image at `sourcePath` in as the instance's image; resolves to it as a data URL. */
export async function setGameInstanceIcon(instanceId: string, sourcePath: string): Promise<string> {
  const reply: unknown = await invoke<unknown>('games_instance_set_icon', { instanceId, sourcePath });
  if (!isImageDataUrl(reply)) throw shapeError('games_instance_set_icon');
  return reply;
}

/**
 * Open an instance's folder in the file manager. A game instance lives in the same instances
 * folder as Minecraft's, so this is the command Minecraft's "Open in Folder" uses.
 */
export async function openGameInstanceFolder(instanceId: string): Promise<void> {
  await invoke<unknown>('open_instance_folder', { instanceId });
}

// ---------------------------------------------------------------------------
// Steam default, manual deploy (the CLI's `games instance default|deploy|undeploy`)
// ---------------------------------------------------------------------------

/** Whether this instance is the one Steam starts for its game when nothing else is pending. */
export async function isDefaultGameInstance(instanceId: string): Promise<boolean> {
  const reply: unknown = await invoke<unknown>('games_instance_is_default', { instanceId });
  if (typeof reply !== 'boolean') throw shapeError('games_instance_is_default');
  return reply;
}

/** Make this instance the one Steam starts for its game. */
export async function setDefaultGameInstance(instanceId: string): Promise<void> {
  await invoke<unknown>('games_instance_set_default', { instanceId });
}

/** What a manual deploy did. `outcome.status` is `up_to_date` or `built`. */
export interface DeployedInstance {
  mode: string;
  outcome: {
    status: 'up_to_date' | 'built';
    linked?: number;
    copied?: number;
    /** The harvest of the old farm, when there was one to harvest. */
    harvest?: {
      copied_to_writable?: string[];
      skipped_redirected?: string[];
      skipped_farm_entries?: string[];
    } | null;
    /** Deployment-folder entries left alone because a folder on the way is a link. */
    skipped_farm_entries?: string[];
  };
}

/** Deploy the game folder now, without launching. `mode` defaults to what a launch would use. */
export async function deployGameInstance(
  instanceId: string,
  mode?: DeploymentChoice,
  skipRedirected?: boolean,
): Promise<DeployedInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_deploy', {
    instanceId,
    mode: mode ?? null,
    skipRedirected: skipRedirected ?? null,
  });
  if (!isRecord(reply) || typeof reply.mode !== 'string' || !isRecord(reply.outcome)) {
    throw shapeError('games_instance_deploy');
  }
  return reply as unknown as DeployedInstance;
}

/** What taking a deployment down kept from the game's writes. */
export interface UndeployedInstance {
  copied_to_writable: string[];
  base_files_changed: unknown[];
  whiteouts_added: string[];
  writable_files_removed: string[];
  /** Files left alone because a folder on the way to them is a link. */
  skipped_redirected?: string[];
  /** Deployment-folder entries left alone for the same reason. */
  skipped_farm_entries?: string[];
}

/** Take the deployed game folder down, keeping what the game wrote. */
export async function undeployGameInstance(instanceId: string, skipRedirected?: boolean): Promise<UndeployedInstance> {
  const reply: unknown = await invoke<unknown>('games_instance_undeploy', {
    instanceId,
    skipRedirected: skipRedirected ?? null,
  });
  if (!isRecord(reply) || !Array.isArray(reply.copied_to_writable)) {
    throw shapeError('games_instance_undeploy');
  }
  return reply as unknown as UndeployedInstance;
}
