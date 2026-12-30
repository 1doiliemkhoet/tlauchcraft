import { describe, expect, it } from 'vitest';
import {
  buildJoinAddresses,
  canBackupWorld,
  canEditServerConfig,
  canRestoreBackup,
  d001Warning,
  isBlockedStopCommand,
  mergeConsoleLogs,
  processDiagnosis,
} from './dedicatedServerState';

describe('dedicated server UI state machine guards', () => {
  it('allows config edits only while Stopped', () => {
    expect(canEditServerConfig('Stopped')).toBe(true);
    for (const state of ['Starting','Running','Stopping','Crashed','OomDetected'] as const) expect(canEditServerConfig(state)).toBe(false);
  });
  it('locks backup and restore while Running', () => {
    expect(canBackupWorld('Running')).toBe(false);
    expect(canRestoreBackup('Running','valid')).toBe(false);
  });
  it('locks restore for missing or corrupt backup manifests', () => {
    expect(canRestoreBackup('Stopped','valid')).toBe(true);
    expect(canRestoreBackup('Stopped','missing_manifest')).toBe(false);
    expect(canRestoreBackup('Stopped','invalid_manifest')).toBe(false);
    expect(canRestoreBackup('Stopped','unsafe_reparse_point')).toBe(false);
  });
  it('diagnoses OOM separately from an ordinary crash', () => {
    expect(processDiagnosis('OomDetected')).toMatch(/Xmx/);
    expect(processDiagnosis('Crashed')).toMatch(/crash reports/);
    expect(processDiagnosis('Stopped')).toBe('');
  });
  it('shows D-001 warning when offline-mode is enabled on Trusted LAN', () => {
    expect(d001Warning(true,false)).toMatch(/online-mode=false/);
    expect(d001Warning(true,true)).toMatch(/private IPv4/);
    expect(d001Warning(false,false)).toBe('');
  });
  it('blocks stop command variants including minecraft:stop and extra args', () => {
    for (const cmd of ['stop', '/stop', '  /STOP  ', 'minecraft:stop', '/Minecraft:Stop', 'stop now']) {
      expect(isBlockedStopCommand(cmd)).toBe(true);
    }
    expect(isBlockedStopCommand('say stop')).toBe(false);
    expect(isBlockedStopCommand('list')).toBe(false);
  });
  it('merges incremental console log deltas, bounds tail, and handles sequence reset', () => {
    const initial = [
      { sequence: 1, stream: 'Stdout', line: 'a' },
      { sequence: 2, stream: 'Stdout', line: 'b' },
    ];
    const appended = mergeConsoleLogs(
      initial,
      {
        next_sequence: 4,
        logs: [
          { sequence: 2, stream: 'Stdout', line: 'dup' },
          { sequence: 3, stream: 'Stdout', line: 'c' },
          { sequence: 4, stream: 'Stdout', line: 'd' },
        ],
      },
      2,
      3,
    );
    expect(appended.afterSequence).toBe(4);
    expect(appended.logs.map(l => l.line)).toEqual(['b', 'c', 'd']);

    const afterReset = mergeConsoleLogs(
      appended.logs,
      {
        next_sequence: 1,
        reset: true,
        logs: [{ sequence: 1, stream: 'Stdout', line: 'fresh-boot' }],
      },
      appended.afterSequence,
      400,
    );
    expect(afterReset.afterSequence).toBe(1);
    expect(afterReset.logs.map(l => l.line)).toEqual(['fresh-boot']);
  });
  it('builds copyable join addresses for Local only, 0.0.0.0 LAN/Radmin, and specific bind', () => {
    const hostIps = [
      { ip: '26.12.34.56', kind: 'radmin_vpn', label: 'Radmin VPN (26.x.x.x)' },
      { ip: '192.168.1.25', kind: 'lan', label: 'LAN (RFC1918)' },
    ];
    expect(buildJoinAddresses('127.0.0.1', 25565, false, hostIps)).toEqual([
      { address: '127.0.0.1:25565', label: 'Local only (chỉ máy này)' },
    ]);
    expect(buildJoinAddresses('0.0.0.0', 25570, true, hostIps)).toEqual([
      { address: '26.12.34.56:25570', label: 'Radmin VPN (26.x.x.x)' },
      { address: '192.168.1.25:25570', label: 'LAN (RFC1918)' },
      { address: '127.0.0.1:25570', label: 'Máy chủ (chơi cùng máy)' },
    ]);
    expect(buildJoinAddresses('192.168.1.25', 25565, true, hostIps)).toEqual([
      { address: '192.168.1.25:25565', label: 'LAN (RFC1918)' },
    ]);
  });
});
