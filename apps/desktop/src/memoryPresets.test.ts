import { describe, expect, it } from 'vitest';
import { memoryPreset } from './memoryPresets';
describe('opt-in memory presets', () => {
  it('keeps 8 GiB on a 32 GiB machine', () => expect(memoryPreset(32768, 'heavy')).toEqual({ xms_mb: 512, xmx_mb: 8192 }));
  it('limits recommendations on 8 GiB machines', () => expect(memoryPreset(8192, 'heavy')).toEqual({ xms_mb: 512, xmx_mb: 6144 }));
  it('handles small supported systems', () => expect(memoryPreset(4096, 'balanced')).toEqual({ xms_mb: 512, xmx_mb: 2048 }));
  it('does not guess unknown memory', () => {
    expect(memoryPreset(NaN, 'heavy')).toBeNull();
    expect(memoryPreset(2048, 'light')).toBeNull();
  });
});
