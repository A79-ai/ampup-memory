import { createContext, useContext } from "react";

/**
 * A page saved to a file (`ampup-memory-client admin … --html`), read with no server behind it: what is in it is all
 * there is. `days`: the window its numbers were counted over (null, all of them), which a reader can't change.
 * `has`: whether it carries an item that a page otherwise reads when it is opened. Null on a live page.
 */
export interface SavedPage {
  days: number | null;
  has: (what: "versions" | "transcript", id: string) => boolean;
}

export const Saved = createContext<SavedPage | null>(null);

export const useSaved = () => useContext(Saved);
