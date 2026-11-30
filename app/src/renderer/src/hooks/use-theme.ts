// SPDX-License-Identifier: GPL-3.0-or-later
import { useCallback, useEffect, useState } from "react";
import type { ThemePref } from "../../../shared/protocol";

// Chromium reports the desktop's color scheme here (KDE publishes it through the settings portal).
const systemDark = window.matchMedia("(prefers-color-scheme: dark)");

export function applyTheme(pref: ThemePref): void {
  const dark = pref === "dark" || (pref === "system" && systemDark.matches);
  document.documentElement.classList.toggle("dark", dark);
}

/** Theme preference, applied to <html>; "system" follows the desktop live. */
export function useTheme(): [ThemePref, (pref: ThemePref) => void] {
  const [pref, setPref] = useState<ThemePref>(window.tweenglass.theme);

  useEffect(() => {
    applyTheme(pref);
    if (pref !== "system") return;
    const onChange = () => applyTheme(pref);
    systemDark.addEventListener("change", onChange);
    return () => systemDark.removeEventListener("change", onChange);
  }, [pref]);

  const set = useCallback((next: ThemePref) => {
    setPref(next);
    void window.tweenglass.setTheme(next);
  }, []);

  return [pref, set];
}
