import type { DedicatedProcessState } from './backend';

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
  if (trustedLan && !onlineMode) return 'D-001: online-mode=false is permitted only on a trusted private LAN; never expose this server to the public Internet.';
  if (trustedLan) return 'Trusted LAN is explicitly enabled and bound to a private IPv4 address.';
  return '';
}
export function isDedicatedProcessState(value: unknown): value is DedicatedProcessState {
  return ['Stopped','Starting','Running','Stopping','Crashed','OomDetected'].includes(String(value));
}
