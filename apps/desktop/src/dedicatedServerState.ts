import type { DedicatedHostIpv4, DedicatedProcessState, DedicatedServerLog, DedicatedServerLogDelta } from './backend';

export function canEditServerConfig(state: DedicatedProcessState): boolean {
  return state === 'Stopped';
}
export function canBackupWorld(state: DedicatedProcessState): boolean {
  return state === 'Stopped';
}
export function canRestoreBackup(state: DedicatedProcessState, manifestStatus: string): boolean {
  return state === 'Stopped' && manifestStatus === 'valid';
}
export function processDiagnosis(state: DedicatedProcessState): string {
  if (state === 'OomDetected') return 'OOM detected: inspect Java 17 heap limit (Xmx) and memory pressure.';
  if (state === 'Crashed') return 'Server crashed: inspect server logs and crash reports.';
  return '';
}
export function d001Warning(trustedLan: boolean, onlineMode: boolean): string {
  if (trustedLan && !onlineMode) return 'D-001: online-mode=false is permitted only on a trusted private LAN / Radmin VPN; never expose this server to the public Internet.';
  if (trustedLan) return 'Trusted LAN is explicitly enabled and bound to a private IPv4 / LAN interface.';
  return '';
}
export function isDedicatedProcessState(value: unknown): value is DedicatedProcessState {
  return ['Stopped','Starting','Running','Stopping','Crashed','OomDetected'].includes(String(value));
}
export function isBlockedStopCommand(command: string): boolean {
  const head = command.trim().split(/\s+/)[0]?.replace(/^\/+/, '') ?? '';
  return /^(minecraft:)?stop$/i.test(head);
}
export function mergeConsoleLogs(
  existing: DedicatedServerLog[],
  delta: DedicatedServerLogDelta,
  afterSequence: number,
  maxLines = 400,
): { logs: DedicatedServerLog[]; afterSequence: number } {
  if (delta.reset) {
    const bounded = delta.logs.slice(-maxLines);
    const nextSeq = bounded.length ? bounded[bounded.length - 1].sequence : delta.next_sequence;
    return { logs: bounded, afterSequence: nextSeq };
  }
  const fresh = delta.logs.filter(item => item.sequence > afterSequence);
  if (!fresh.length) {
    return { logs: existing, afterSequence: Math.max(afterSequence, delta.next_sequence) };
  }
  const nextSeq = Math.max(afterSequence, delta.next_sequence, ...fresh.map(item => item.sequence));
  return { logs: [...existing, ...fresh].slice(-maxLines), afterSequence: nextSeq };
}
export type JoinAddressEntry = { address: string; label: string };
export function buildJoinAddresses(
  bind: string,
  port: number,
  trustedLan: boolean,
  hostIps: DedicatedHostIpv4[],
): JoinAddressEntry[] {
  const safePort = Number.isInteger(port) && port >= 1 && port <= 65535 ? port : 25565;
  const trimmedBind = bind.trim();
  if (!trustedLan || trimmedBind === '127.0.0.1' || !trimmedBind) {
    return [{ address: `127.0.0.1:${safePort}`, label: 'Local only (chỉ máy này)' }];
  }
  if (trimmedBind === '0.0.0.0') {
    const entries: JoinAddressEntry[] = hostIps.map(item => ({
      address: `${item.ip}:${safePort}`,
      label: item.label,
    }));
    entries.push({ address: `127.0.0.1:${safePort}`, label: 'Máy chủ (chơi cùng máy)' });
    return entries;
  }
  const matched = hostIps.find(item => item.ip === trimmedBind);
  return [{ address: `${trimmedBind}:${safePort}`, label: matched?.label ?? 'Trusted LAN' }];
}
