// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * Frame-generation multiplier for a source at `baseFps` on a `hz` screen.
 *
 * With vsync every frame lands on a screen refresh, so the output looks smooth
 * only when each frame gets the same number of refreshes: hz / (base * m) must
 * be a whole number. 60 fps on 180 Hz at 2x is 120 fps, shown 1, 2, 1, 2...
 * refreshes (uneven, it looks like interpolation isn't working); at 3x every
 * frame gets exactly one. Prefer the largest multiplier that divides evenly
 * and fits under the refresh rate; otherwise the largest that fits.
 */
export function recommend(baseFps: number, hz: number): 2 | 3 | 4 {
  const fits = [4, 3, 2].filter((m) => baseFps * m <= hz * 1.02);
  const even = fits.find((m) => {
    const ratio = hz / (baseFps * m);
    return Math.abs(ratio - Math.round(ratio)) < 0.05;
  });
  return (even ?? fits[0] ?? 2) as 2 | 3 | 4;
}
