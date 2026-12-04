// The pages as `ampup-memory serve --local` serves them at /studio: the memory of the server they come from,
// read as its one caller. No sign-in and no org: the server serves one memory, on this machine only.
import { StrictMode, useEffect, useMemo, useState } from "react";
import { createRoot } from "react-dom/client";
import "@fontsource/atkinson-hyperlegible-next/400.css";
import "@fontsource/atkinson-hyperlegible-next/600.css";
import "@fontsource/atkinson-hyperlegible-next/700.css";
import "@fontsource/atkinson-hyperlegible-mono/400.css";
import { LocalTransport, MemoryStudio } from "./index";
import "./local.css";

type Theme = "light" | "dark" | "system";
const THEMES: [Theme, string][] = [
  ["system", "System"],
  ["light", "Light"],
  ["dark", "Dark"],
];
const KEY = "ampup-memory-studio:theme";

function readTheme(): Theme {
  try {
    const t = localStorage.getItem(KEY);
    if (t === "light" || t === "dark" || t === "system") return t;
  } catch {
    // Storage refused (a private window): the system's.
  }
  return "system";
}

/** The AmpUp mark (the favicon's): the two strokes in the bar's ink, the star in AmpUp gold. */
function AmpUpMark({ size = 22 }: { size?: number }) {
  return (
    <svg className="ampup-mark" viewBox="0 0 32 36" width={(size * 32) / 36} height={size} aria-hidden>
      <path
        fill="currentColor"
        d="M31.945 26.1455C32.1499 26.685 31.7567 27.2647 31.1858 27.2647H27.3868C26.7137 27.2647 26.11 26.845 25.8684 26.2089L16.5268 1.61916C16.3219 1.07975 16.7152 0.5 17.2861 0.5L21.0851 0.5C21.7582 0.5 22.3618 0.919719 22.6035 1.5558L31.945 26.1455Z"
      />
      <path
        fill="currentColor"
        d="M0.05498 26.1455C-0.149941 26.685 0.243341 27.2647 0.814186 27.2647H4.61318C5.28633 27.2647 5.88995 26.845 6.1316 26.2089L15.4732 1.61916C15.6781 1.07975 15.2848 0.5 14.7139 0.5L10.9149 0.5C10.2418 0.5 9.63818 0.919719 9.39653 1.5558L0.05498 26.1455Z"
      />
      <path
        fill="#D2A232"
        d="M13.7834 25.1235C15.6357 23.2482 15.2476 19.0294 15.8983 19.0294C16.5491 19.0294 16.161 23.1659 18.0132 25.0412C19.8655 26.9165 24.0326 26.6059 24.0326 27.2647C24.0326 27.9235 19.8655 27.5306 18.0132 29.4059C16.161 31.2812 16.5491 35.5 15.8983 35.5C15.2476 35.5 15.6357 31.2812 13.7834 29.4059C11.9311 27.5306 7.76407 27.9235 7.76407 27.2647C7.76407 26.6059 11.9311 26.9988 13.7834 25.1235Z"
      />
    </svg>
  );
}

function Local() {
  // A skill the memory compiled shows the AmpUp mark, as the header does.
  const transport = useMemo(
    () => Object.assign(new LocalTransport(), { compiledMark: () => <AmpUpMark /> }),
    [],
  );
  const [theme, setTheme] = useState<Theme>(readTheme);
  useEffect(() => {
    // The page around the pages follows too (its background, the scrollbars).
    document.documentElement.dataset.studioTheme = theme;
    try {
      localStorage.setItem(KEY, theme);
    } catch {
      // Not kept: it still applies to this page.
    }
  }, [theme]);
  return (
    <div className="local-shell">
      <header className="local-top">
        <a className="local-brand" href="#/home">
          <AmpUpMark size={22} />
          <span>AmpUp Memory</span>
          <span className="local-where">this machine</span>
        </a>
        <label className="local-theme">
          <span>Theme</span>
          <select value={theme} onChange={(e) => setTheme(e.target.value as Theme)}>
            {THEMES.map(([t, label]) => (
              <option key={t} value={t}>
                {label}
              </option>
            ))}
          </select>
        </label>
      </header>
      <main className="local-main">
        <MemoryStudio transport={transport} org="Local memory" theme={theme} />
      </main>
    </div>
  );
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <Local />
  </StrictMode>,
);
