import type { BlockedMod, GameInstance, GameStatus, JavaSettings, MemoryInfo, ProgressEvent, LaunchPreflight } from './backend';

// Deterministic UI state rules, independent of Tauri I/O.
export function backendError(error: unknown): string {
  if (typeof error === 'string' && error.trim()) return error;
  if (error instanceof Error && error.message.trim()) return error.message;
  return String(error);
}
export function installFailure(event: ProgressEvent): string | undefined {
  return event.phase === 'failed' ? event.message_key : undefined;
}
export function terminalInstallEvent(event: ProgressEvent): boolean {
  return ['ready', 'failed', 'cancelled'].includes(event.phase) && Boolean(event.instance_id);
}
export function canCancelInstall(status: GameStatus | undefined): boolean {
  return status?.installing === true &&
    ['planned','downloading','verifying'].includes(status.install_state);
}
export function canPlayInstance(instance: GameInstance | undefined, profileId: string,
  ready: LaunchPreflight | null, status?: GameStatus): boolean {
  return Boolean(instance?.state === 'ready' && (instance.loader.kind === 'vanilla' || instance.loader.kind === 'forge') &&
    instance.profile_id === profileId && ready?.instance_id === instance.id &&
    (!status || (!status.installing && status.process_state !== 'running' &&
      status.process_state !== 'crashed')));
}
export function validateJavaForm(prefs: JavaSettings | null, _mem: MemoryInfo | null): string | undefined {
  if (!prefs) return 'Select an instance and load Java settings.';
  const {xms_mb: xms, xmx_mb: xmx} = prefs;
  if (!Number.isInteger(xms) || !Number.isInteger(xmx) || xms < 256 || xmx < xms || xmx > 65536)
    return 'RAM must satisfy 256 MB <= Xms <= Xmx <= 65536 MB.';
  return undefined;
}

/** Snapshot from Rust, never an optimistic "request accepted" completion. */
export function backendStatusLine(status: GameStatus): string {
  const message = status.last_error ? ` · error: ${status.last_error}` : '';
  const job = status.installing ? ' · worker running' : '';
  return `instance ${status.instance_id}: ${status.install_state}${job}${message}`;
}
export function backendStatusSignature(status: GameStatus): string {
  return [status.install_state, status.installing, status.process_state, status.last_error ?? ''].join('|');
}
export function isInstallPending(status: GameStatus): boolean {
  return status.installing || ['planned', 'downloading', 'verifying'].includes(status.install_state);
}

export function downloadEventsForView(events: ProgressEvent[], showAll: boolean): ProgressEvent[] {
  return showAll ? events : events.slice(0, 24);
}
export function statusPollInterval(statuses: GameStatus[]): number {
  return statuses.some(isInstallPending) ? 2400 : 9000;
}

export function canImportBlockedMod(mod: BlockedMod): boolean {
  return mod.availability === 'needs_manual_download' && mod.can_manual_import === true &&
    mod.project_id > 0 && mod.file_id > 0 && Boolean(mod.file_name);
}
export function blockedModStatus(mod: BlockedMod): string {
  if (mod.availability === 'metadata_denied_403') return 'Metadata denied (HTTP 403) — manual import blocked';
  if (mod.availability === 'needs_manual_download') return 'Needs manual download';
  if (mod.availability === 'permission_denied') return 'Permission denied';
  return mod.availability.replaceAll('_', ' ');
}

export type LanSkinMode = 'host' | 'guest';
export function lanSkinModeLabel(mode: LanSkinMode): string {
  return mode === 'host' ? 'Host' : 'Guest';
}
export function lanSkinConfiguredLabel(active: boolean): string {
  return active ? 'LAN Skin Configured (Unverified in-game)' : 'LAN Skin inactive';
}
export function redactLanSkinSecrets(message: string, secrets: Array<string | null | undefined>): string {
  let redacted = message;
  for (const secret of secrets) {
    if (secret) redacted = redacted.split(secret).join('[REDACTED]');
  }
  return redacted;
}
export function lanSkinHttpError(status: number): string {
  const known: Record<number,string> = {
    400: 'Invalid join request or PNG (HTTP 400)',
    401: 'Session Token rejected (HTTP 401)',
    403: 'Peer identity or LAN source denied (HTTP 403)',
    409: 'Offline username already joined (HTTP 409)',
    413: 'Skin payload or session quota exceeded (HTTP 413)',
  };
  return known[status] ?? `LAN Skin service error (HTTP ${status})`;
}
