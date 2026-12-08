/**
 * IPC wrappers for the tools slice (external programs such as Nemesis that write into an
 * instance, with their output tracked: MASTER_SPEC §26.9).
 *
 * The replies mirror `desktop/src-tauri/src/games/tools.rs`. Every read the screen acts on
 * (the list, a run's answer, the swap's costs and status) rejects a reply of any other shape, so
 * a missing answer is never shown as "no tools" or as a finished run.
 */

import { Channel, invoke } from '@tauri-apps/api/core';

/** Whether a tool's output is what the instance's inputs would build now. */
export type OutputStatus = 'current' | 'stale' | 'unknown' | 'conflict';

/** The capture a person picks on the screen. `swap` is never the default. */
export type CaptureChoice = 'auto' | 'vfs' | 'links' | 'swap';

/** How an input is filled in. */
export type ToolInputKind = 'file' | 'folder' | 'choice' | 'text' | 'flag';

/** One value a tool asks the player for before it runs (MASTER_SPEC §30.12). */
export interface ToolInput {
  id: string;
  label: string;
  kind: ToolInputKind;
  required: boolean;
  default: string | null;
  choices: string[];
  /** The command-line argument the value is passed as. */
  arg: string | null;
}

/** What captured a run that ran. */
export type CaptureMethod = 'vfs' | 'links' | 'swap' | 'linux_view';

export interface ToolRow {
  toolId: string;
  name: string;
  /** Still declared by the game. False for output whose tool the game no longer declares. */
  declared: boolean;
  current: string | null;
  previous: string | null;
  /** `null` when the instance has no output for this tool yet. */
  status: OutputStatus | null;
  /** Another tool that conflicts with this one has enabled output as well. */
  conflicts: boolean;
  /** Whether the tool writes a generated layer or imports a whole mod. */
  outputKind: 'generated_layer' | 'mod';
  /** The folder a mod-output tool writes. */
  outputFolder: string | null;
  /** A mod (or the game) provides the tool here. False for a tool listed only for its output. */
  installed: boolean;
  /** Where the executable is in the game folder, when it is installed. */
  exe: string | null;
  /** The mod that provides it; `null` for the game's own files or when it is not installed. */
  fromMod: string | null;
  /** The tool has nothing to build (an editor, a sorter): the screen offers "Run", with no build status. */
  runOnly: boolean;
  /** Whether the tool runs once for the instance or once per content item the player picks. */
  scope: 'instance' | 'item';
  /** The values the tool asks for before it runs. */
  inputs: ToolInput[];
  /** Values already saved for this instance, by input id. */
  inputValues: Record<string, string>;
}

/** The tools present in an instance: the ones installed here, and the ones with output here. */
export interface ToolsView {
  instanceId: string;
  tools: ToolRow[];
  /** Every tool the game recognises by name, installed or not. */
  known: string[];
}

export interface SwapCosts {
  installDir: string;
  dataFiles: number;
  dataBytes: number;
  sameVolume: boolean;
  copyKind: 'kept' | 'per_run';
  copyFolder: string;
  keptCopyExists: boolean;
  copyFiles: number;
  copyBytes: number;
  /** `null` when the free space on the copy's volume cannot be read. */
  freeBytes: number | null;
  steamRunning: boolean;
}

export type ToolOffer = { offer: 'copySwap'; costs: SwapCosts } | { offer: 'switchToLinks' };

export interface InstallChanges {
  created: string[];
  changed: string[];
  deleted: string[];
  mayBeIncomplete: boolean;
  unavailable: string | null;
}

export interface SwapReport {
  copy: 'kept' | 'per_run';
  copiedInFiles: number;
  copiedInBytes: number;
  capturedFiles: number;
  deletedFiles: number;
  refreshedFiles: number;
  refreshedBytes: number;
}

export interface RunReport {
  toolId: string;
  name: string;
  run: string;
  capture: CaptureMethod;
  captureReason: string | null;
  dpiWarning?: string;
  promoted: boolean;
  current: string | null;
  previous: string | null;
  written: string[];
  deleted: string[];
  exitCode: number | null;
  cancelled: boolean;
  failedFolder: string | null;
  failure: string | null;
  copiedLayer: string | null;
  installChanges: InstallChanges;
  swap: SwapReport | null;
  offers: ToolOffer[];
  unchangedDropped: number;
}

/** What a run answered: a finished run, or a question that nothing ran for. */
export type RunResult =
  | { status: 'finished'; outcome: RunReport }
  | { status: 'vfsRefused'; reason: string; next: 'links' | 'swap' | null; offers: ToolOffer[] }
  | { status: 'needsSwap'; tool: string }
  | { status: 'busyPrefix'; message: string }
  | { status: 'outputFolderNotEmpty'; folder: string; aside: string };

export interface ToolRunOptions {
  refusal?: string;
  confirmSwap?: boolean;
  moveAside?: boolean;
  endRunning?: boolean;
  onStarted?: (operationId: string) => void;
}

export interface InterruptedSwap {
  /** `null` when the journal cannot be read, so the tool is unknown. */
  tool: string | null;
  running: boolean;
  unreadable: string | null;
}

export interface SwapStatus {
  interrupted: InterruptedSwap | null;
}

export interface DiffReport {
  toolId: string;
  previous: string;
  current: string;
  added: string[];
  changed: string[];
  removed: string[];
}

export interface RemoveReply {
  removedGenerations: string[];
  view: ToolsView;
}

export interface RestoreReply {
  restoredTools: string[];
}

/** One tool the person added to the instance's own list. */
export interface UserToolRow {
  id: string;
  /** The id the tool runs under, namespaced away from the game's declared tools. */
  toolId: string;
  name: string;
  /** Game-relative path, with forward slashes, or an absolute path outside the game. */
  exe: string;
  args: string[];
  knownToolId: string | null;
  outputIsMod: boolean;
  outputFolder: string | null;
  /** Its executable is not there now (its mod is off or gone). It stays listed until removed. */
  missing: boolean;
  /** The player said it builds files the game reads, so its output is tracked as a build. */
  keepsOutput: boolean;
}

/** One earlier output of a mod-output tool. */
export interface ToolOutput {
  itemId: string;
  name: string;
  addedAtUnixMs: number;
}

export interface UserToolsView {
  instanceId: string;
  tools: UserToolRow[];
}

/** One executable `Find tools` offers, for the person to confirm. */
export interface ToolCandidate {
  exe: string;
  modId: string;
  /** Empty when no enabled mod ships it. */
  modName: string;
  /** A mod, the instance's own files (its writable layer), or the game. */
  source: 'mod' | 'instanceFiles' | 'game';
  knownToolId: string | null;
  suggestedName: string;
  alreadyAdded: boolean;
}

const isString = (value: unknown): value is string => typeof value === 'string';
const isNullableString = (value: unknown): value is string | null => value === null || typeof value === 'string';
const isStringArray = (value: unknown): value is string[] => Array.isArray(value) && value.every(isString);
const isNumber = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value);
const isNullableNumber = (value: unknown): value is number | null => value === null || isNumber(value);
const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const OUTPUT_STATUSES: readonly string[] = ['current', 'stale', 'unknown', 'conflict'];

function isToolRow(value: unknown): value is ToolRow {
  if (!isObject(value)) return false;
  return isString(value.toolId)
    && isString(value.name)
    && typeof value.declared === 'boolean'
    && isNullableString(value.current)
    && isNullableString(value.previous)
    && (value.status === null || (isString(value.status) && OUTPUT_STATUSES.includes(value.status)))
    && typeof value.conflicts === 'boolean'
    && (value.outputKind === 'generated_layer' || value.outputKind === 'mod')
    && isNullableString(value.outputFolder)
    && typeof value.installed === 'boolean'
    && isNullableString(value.exe)
    && isNullableString(value.fromMod)
    && typeof value.runOnly === 'boolean'
    && (value.scope === 'instance' || value.scope === 'item')
    && Array.isArray(value.inputs)
    && value.inputs.every(isToolInput)
    && isObject(value.inputValues)
    && Object.values(value.inputValues).every(isString);
}

function isToolInput(value: unknown): value is ToolInput {
  if (!isObject(value)) return false;
  return isString(value.id)
    && isString(value.label)
    && (value.kind === 'file' || value.kind === 'folder' || value.kind === 'choice'
      || value.kind === 'text' || value.kind === 'flag')
    && typeof value.required === 'boolean'
    && isNullableString(value.default)
    && isStringArray(value.choices)
    && isNullableString(value.arg);
}

export function isToolsView(value: unknown): value is ToolsView {
  return isObject(value)
    && isString(value.instanceId)
    && Array.isArray(value.tools)
    && value.tools.every(isToolRow)
    && isStringArray(value.known);
}

export function isSwapCosts(value: unknown): value is SwapCosts {
  if (!isObject(value)) return false;
  return isString(value.installDir)
    && isNumber(value.dataFiles)
    && isNumber(value.dataBytes)
    && typeof value.sameVolume === 'boolean'
    && (value.copyKind === 'kept' || value.copyKind === 'per_run')
    && isString(value.copyFolder)
    && typeof value.keptCopyExists === 'boolean'
    && isNumber(value.copyFiles)
    && isNumber(value.copyBytes)
    && isNullableNumber(value.freeBytes)
    && typeof value.steamRunning === 'boolean';
}

function isOffer(value: unknown): value is ToolOffer {
  if (!isObject(value)) return false;
  if (value.offer === 'switchToLinks') return true;
  return value.offer === 'copySwap' && isSwapCosts(value.costs);
}

function isRunReport(value: unknown): value is RunReport {
  if (!isObject(value)) return false;
  const changes = value.installChanges;
  return isString(value.toolId)
    && isString(value.name)
    && isString(value.run)
    && (value.capture === 'vfs' || value.capture === 'links' || value.capture === 'swap' || value.capture === 'linux_view')
    && isNullableString(value.captureReason)
    && (value.dpiWarning === undefined || isString(value.dpiWarning))
    && typeof value.promoted === 'boolean'
    && isNullableString(value.current)
    && isNullableString(value.previous)
    && isStringArray(value.written)
    && isStringArray(value.deleted)
    && isNullableNumber(value.exitCode)
    && typeof value.cancelled === 'boolean'
    && isNullableString(value.failedFolder)
    && isNullableString(value.failure)
    && isNullableString(value.copiedLayer)
    && isObject(changes)
    && isStringArray(changes.created)
    && isStringArray(changes.changed)
    && isStringArray(changes.deleted)
    && typeof changes.mayBeIncomplete === 'boolean'
    && isNullableString(changes.unavailable)
    && (value.swap === null || isObject(value.swap))
    && Array.isArray(value.offers)
    && value.offers.every(isOffer)
    && isNumber(value.unchangedDropped);
}

export function isRunResult(value: unknown): value is RunResult {
  if (!isObject(value)) return false;
  if (value.status === 'finished') return isRunReport(value.outcome);
  if (value.status === 'vfsRefused') {
    return isString(value.reason)
      && (value.next === null || value.next === 'links' || value.next === 'swap')
      && Array.isArray(value.offers)
      && value.offers.every(isOffer);
  }
  if (value.status === 'needsSwap') return isString(value.tool);
  if (value.status === 'busyPrefix') return isString(value.message);
  if (value.status === 'outputFolderNotEmpty') return isString(value.folder) && isString(value.aside);
  return false;
}

export function isSwapStatus(value: unknown): value is SwapStatus {
  if (!isObject(value)) return false;
  if (value.interrupted === null) return true;
  const swap = value.interrupted;
  return isObject(swap)
    && isNullableString(swap.tool)
    && typeof swap.running === 'boolean'
    && isNullableString(swap.unreadable);
}

function isDiffReport(value: unknown): value is DiffReport {
  return isObject(value)
    && isString(value.toolId)
    && isString(value.previous)
    && isString(value.current)
    && isStringArray(value.added)
    && isStringArray(value.changed)
    && isStringArray(value.removed);
}

function isRemoveReply(value: unknown): value is RemoveReply {
  return isObject(value) && isStringArray(value.removedGenerations) && isToolsView(value.view);
}

function isRestoreReply(value: unknown): value is RestoreReply {
  return isObject(value) && isStringArray(value.restoredTools);
}

function isUserToolRow(value: unknown): value is UserToolRow {
  return isObject(value)
    && isString(value.id)
    && isString(value.name)
    && isString(value.exe)
    && isStringArray(value.args)
    && isNullableString(value.knownToolId)
    && isString(value.toolId)
    && typeof value.outputIsMod === 'boolean'
    && isNullableString(value.outputFolder)
    && typeof value.missing === 'boolean'
    && typeof value.keepsOutput === 'boolean';
}

function isToolOutput(value: unknown): value is ToolOutput {
  return isObject(value)
    && isString(value.itemId)
    && isString(value.name)
    && isNumber(value.addedAtUnixMs);
}

export function isUserToolsView(value: unknown): value is UserToolsView {
  return isObject(value)
    && isString(value.instanceId)
    && Array.isArray(value.tools)
    && value.tools.every(isUserToolRow);
}

function isToolCandidate(value: unknown): value is ToolCandidate {
  return isObject(value)
    && isString(value.exe)
    && isString(value.modId)
    && isString(value.modName)
    && isNullableString(value.knownToolId)
    && isString(value.suggestedName)
    && typeof value.alreadyAdded === 'boolean';
}

function expectReply<T>(command: string, value: unknown, guard: (value: unknown) => value is T): T {
  if (!guard(value)) {
    throw new Error(`${command} did not return the reply the screen expects.`);
  }
  return value;
}

/** The tools the instance's game declares, with the output each has here. Rejects a malformed reply. */
export async function listGameTools(instanceId: string): Promise<ToolsView> {
  const reply = await invoke<unknown>('games_tools_list', { instanceId });
  return expectReply('games_tools_list', reply, isToolsView);
}

/**
 * Run a tool. `refusal` is the reason the virtual file system gave, when the person has chosen the
 * tier that runs instead. `confirmSwap` must be true for a swap, and only once its costs were shown.
 */
export async function runGameTool(
  instanceId: string,
  toolId: string,
  capture: CaptureChoice,
  options: ToolRunOptions & { itemId?: string } = {},
): Promise<RunResult> {
  const reply = await invoke<unknown>('games_tools_run', {
    instanceId,
    toolId,
    capture,
    refusal: options.refusal ?? null,
    confirmSwap: options.confirmSwap ?? false,
    itemId: options.itemId ?? null,
    ...(options.endRunning ? { endRunning: true } : {}),
    ...(options.onStarted ? { onStarted: new Channel(options.onStarted) } : {}),
    ...(navigator.platform.startsWith('Linux')
      ? { scale: Math.min(300, Math.max(100, Math.round(window.devicePixelRatio * 100))) }
      : {}),
  });
  return expectReply('games_tools_run', reply, isRunResult);
}

/** Save the values a tool's form was filled in with. A blank value removes the saved one. */
export async function saveGameToolInputs(
  instanceId: string,
  toolId: string,
  values: Record<string, string>,
): Promise<void> {
  await invoke<unknown>('games_tools_save_inputs', { instanceId, toolId, values });
}

/** Ask the person for a file. Uses the app's picker command; null when they cancel. */
export async function pickToolFile(title: string): Promise<string | null> {
  const picked = await invoke<unknown>('pick_open_file', { title, extensions: [] });
  return isString(picked) && picked.trim() !== '' ? picked : null;
}

/** Ask the person for a folder. Uses the app's picker command; null when they cancel. */
export async function pickToolFolder(title: string): Promise<string | null> {
  const picked = await invoke<unknown>('pick_directory', { title });
  return isString(picked) && picked.trim() !== '' ? picked : null;
}

/** Roll the tool's output back to its previous generation. Returns the instance's tools as they now are. */
export async function rollbackGameTool(instanceId: string, toolId: string): Promise<ToolsView> {
  const reply = await invoke<unknown>('games_tools_rollback', { instanceId, toolId });
  return expectReply('games_tools_rollback', reply, isToolsView);
}

/** Remove the tool's output and its generations. Returns the instance's tools as they now are. */
export async function removeGameTool(instanceId: string, toolId: string): Promise<RemoveReply> {
  const reply = await invoke<unknown>('games_tools_remove', { instanceId, toolId });
  return expectReply('games_tools_remove', reply, isRemoveReply);
}

/** The files the tool's latest output changed, against the generation before it. */
export async function diffGameTool(instanceId: string, toolId: string): Promise<DiffReport> {
  const reply = await invoke<unknown>('games_tools_diff', { instanceId, toolId });
  return expectReply('games_tools_diff', reply, isDiffReport);
}

/** What a full-copy swap of this instance would cost. Changes nothing. */
export async function gameToolSwapCosts(instanceId: string): Promise<SwapCosts> {
  const reply = await invoke<unknown>('games_tools_swap_costs', { instanceId });
  return expectReply('games_tools_swap_costs', reply, isSwapCosts);
}

/** Whether a swap of this instance was interrupted and is waiting to be put back. */
export async function gameToolSwapStatus(instanceId: string): Promise<SwapStatus> {
  const reply = await invoke<unknown>('games_tools_swap_status', { instanceId });
  return expectReply('games_tools_swap_status', reply, isSwapStatus);
}

/** Put back the real Data folder of an interrupted swap. */
export async function restoreGameToolSwap(instanceId: string): Promise<RestoreReply> {
  const reply = await invoke<unknown>('games_tools_swap_restore', { instanceId });
  return expectReply('games_tools_swap_restore', reply, isRestoreReply);
}

/** The tools the person added to this instance. Rejects a malformed reply. */
export async function listUserTools(instanceId: string): Promise<UserToolsView> {
  const reply = await invoke<unknown>('games_user_tools_list', { instanceId });
  return expectReply('games_user_tools_list', reply, isUserToolsView);
}

/** Add one executable to the instance's own list. */
export async function addUserTool(
  instanceId: string,
  tool: { name: string; exe: string; args: string[]; outputIsMod?: boolean; outputFolder?: string | null; keepsOutput?: boolean },
): Promise<UserToolRow> {
  const reply = await invoke<unknown>('games_user_tools_add', {
    instanceId,
    name: tool.name,
    exe: tool.exe,
    args: tool.args,
    outputIsMod: tool.outputIsMod ?? false,
    outputFolder: tool.outputFolder ?? null,
    keepsOutput: tool.keepsOutput ?? false,
  });
  return expectReply('games_user_tools_add', reply, isUserToolRow);
}

/** Run one of the person's own tools through the same pipeline as a declared one. */
export async function runUserTool(
  instanceId: string,
  id: string,
  capture: CaptureChoice,
  options: ToolRunOptions = {},
): Promise<RunResult> {
  const reply = await invoke<unknown>('games_user_tools_run', {
    instanceId,
    id,
    capture,
    refusal: options.refusal ?? null,
    confirmSwap: options.confirmSwap ?? false,
    moveAside: options.moveAside ?? false,
    ...(options.endRunning ? { endRunning: true } : {}),
    ...(options.onStarted ? { onStarted: new Channel(options.onStarted) } : {}),
  });
  return expectReply('games_user_tools_run', reply, isRunResult);
}

/** A mod-output tool's earlier outputs, newest last. */
export async function listToolOutputs(instanceId: string, toolId: string): Promise<ToolOutput[]> {
  const reply = await invoke<unknown>('games_tools_outputs', { instanceId, toolId });
  if (!Array.isArray(reply) || !reply.every(isToolOutput)) {
    throw new Error('games_tools_outputs did not return the reply the screen expects.');
  }
  return reply;
}

/** Point a mod-output tool's layer back at an earlier output. */
export async function useToolOutput(instanceId: string, toolId: string, itemId: string): Promise<ToolOutput[]> {
  const reply = await invoke<unknown>('games_tools_use_output', { instanceId, toolId, itemId });
  if (!Array.isArray(reply) || !reply.every(isToolOutput)) {
    throw new Error('games_tools_use_output did not return the reply the screen expects.');
  }
  return reply;
}

/** A user tool's earlier mod outputs, newest last. */
export async function listUserToolOutputs(instanceId: string, id: string): Promise<ToolOutput[]> {
  const reply = await invoke<unknown>('games_user_tools_outputs', { instanceId, id });
  if (!Array.isArray(reply) || !reply.every(isToolOutput)) {
    throw new Error('games_user_tools_outputs did not return the reply the screen expects.');
  }
  return reply;
}

/** Point a user tool's layer back at one of its earlier outputs. */
export async function useUserToolOutput(instanceId: string, id: string, itemId: string): Promise<ToolOutput[]> {
  const reply = await invoke<unknown>('games_user_tools_use_output', { instanceId, id, itemId });
  if (!Array.isArray(reply) || !reply.every(isToolOutput)) {
    throw new Error('games_user_tools_use_output did not return the reply the screen expects.');
  }
  return reply;
}

/** Remove a tool from the instance's own list. Returns the list as it now is. */
export async function removeUserTool(instanceId: string, id: string): Promise<UserToolsView> {
  const reply = await invoke<unknown>('games_user_tools_remove', { instanceId, id });
  return expectReply('games_user_tools_remove', reply, isUserToolsView);
}

/** Ask the person for a program anywhere on this PC (null if they cancel). Uses the app's picker. */
export async function pickProgram(): Promise<string | null> {
  const picked = await invoke<unknown>('pick_open_file', { title: 'Choose a program', extensions: ['exe'] });
  return typeof picked === 'string' && picked.trim() !== '' ? picked : null;
}

/** Look through the instance's enabled mods for executables. Adds nothing. */
export async function findUserTools(instanceId: string): Promise<ToolCandidate[]> {
  const reply = await invoke<unknown>('games_user_tools_find', { instanceId });
  if (!Array.isArray(reply) || !reply.every(isToolCandidate)) {
    throw new Error('games_user_tools_find did not return the reply the screen expects.');
  }
  return reply;
}

/**
 * Delete the instance's kept copy of the game's Data folder (the CLI's `games tools-swap
 * remove-copy`). Resolves `true` when a copy was deleted, `false` when there was none. The next
 * swap run copies Data again.
 */
export async function removeKeptSwapCopy(instanceId: string): Promise<boolean> {
  const reply = await invoke<unknown>('games_tools_swap_remove_copy', { instanceId });
  if (typeof reply !== 'boolean') throw new Error('games_tools_swap_remove_copy sent an unexpected reply.');
  return reply;
}
