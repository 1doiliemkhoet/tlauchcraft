export type MemoryPreset = 'light' | 'balanced' | 'heavy';
export type Heap = { xms_mb: number; xmx_mb: number };

// Suggestions only: never rewrite saved settings or reject launch based on free RAM.
// Reserve roughly 25% of installed RAM (at least 2 GiB) in this recommendation.
export function memoryPreset(totalMb: number, preset: MemoryPreset): Heap | null {
  if (!Number.isFinite(totalMb) || totalMb < 4096) return null;
  const target = { light: 2048, balanced: 4096, heavy: 8192 }[preset];
  const budget = Math.floor(Math.min(totalMb * 0.75, totalMb - 2048) / 256) * 256;
  const xmx = Math.min(target, budget);
  return { xms_mb: 512, xmx_mb: xmx };
}
