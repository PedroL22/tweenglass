// SPDX-License-Identifier: GPL-3.0-or-later
// The desktop's color scheme, from the XDG Settings portal (org.freedesktop.appearance).
//
// Chromium decides "dark" from the GTK theme name, so on KDE with the "Breeze" GTK theme it
// reports light even when Plasma is dark. The portal has the real answer and announces changes.

import { type ChildProcess, execFile, spawn } from "node:child_process";
import { createInterface } from "node:readline";

/** null when the desktop has no preference (or there's no portal). */
export type ColorScheme = "dark" | "light" | null;

const PORTAL = [
  "--session",
  "--dest",
  "org.freedesktop.portal.Desktop",
  "--object-path",
  "/org/freedesktop/portal/desktop",
];

export function readColorScheme(): Promise<ColorScheme> {
  return new Promise((resolve) => {
    execFile(
      "gdbus",
      [
        "call",
        ...PORTAL,
        "--method",
        "org.freedesktop.portal.Settings.ReadOne",
        "org.freedesktop.appearance",
        "color-scheme",
      ],
      { timeout: 2000 },
      (err, stdout) => {
        const value = err ? null : stdout.match(/uint32 (\d)/)?.[1];
        resolve(value === "1" ? "dark" : value === "2" ? "light" : null);
      },
    );
  });
}

/** Calls `onChange` whenever the desktop's color scheme changes. Returns a stop function. */
export function watchColorScheme(onChange: (scheme: ColorScheme) => void): () => void {
  let proc: ChildProcess | null = null;
  let stopped = false;
  const start = () => {
    proc = spawn("gdbus", ["monitor", ...PORTAL], { stdio: ["ignore", "pipe", "ignore"] });
    proc.on("error", () => {});
    if (proc.stdout) {
      createInterface({ input: proc.stdout }).on("line", (line) => {
        if (line.includes("SettingChanged") && line.includes("'color-scheme'")) {
          void readColorScheme().then(onChange);
        }
      });
    }
    proc.on("exit", () => {
      if (!stopped) setTimeout(start, 5000);
    });
  };
  start();
  return () => {
    stopped = true;
    proc?.kill();
  };
}
