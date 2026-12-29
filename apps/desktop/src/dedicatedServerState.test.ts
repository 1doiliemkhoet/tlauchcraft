import { describe, expect, it } from 'vitest';
import { canBackupWorld, canEditServerConfig, canRestoreBackup, d001Warning, processDiagnosis } from './dedicatedServerState';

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
});
