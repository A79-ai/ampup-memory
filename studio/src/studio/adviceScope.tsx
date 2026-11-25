import "./advice-page.css";
import { useChoice, useOption } from "../memory/hashOptions";

// What every total in Advice is counted over, shared by its Advice and Serving tabs: one window (`days` in the link:
// 7, 30, 90 or all; 30 when it names none) and one set of notes (the team's and the reader's own, or for the org's
// admins one person's own in the reader's place: `person` in the link), shown all at once or only the reader's own or
// the team's (`show`: the All / Mine / Team pill above both tabs). Moving between the tabs keeps all three.

/** The windows, as the link names them (`#/advice?days=7`; 30 days when it names none). */
export const RANGES = [
  { id: "7", days: 7, label: "7 days" },
  { id: "30", days: 30, label: "30 days" },
  { id: "90", days: 90, label: "90 days" },
  { id: "all", days: null, label: "All" },
] as const;
const RANGE_IDS = RANGES.map((r) => r.id);
type RangeId = (typeof RANGES)[number]["id"];

/** The link's options Advice's tabs carry from one to the other. */
export const SCOPE_OPTIONS = ["days", "person", "show"] as const;

/**
 * The window and whose own notes are counted, as the link says. `person` is honoured for the org's admins only (the
 * server refuses anyone else naming another person); empty, the reader's own.
 */
export function useAdviceScope(admin: boolean) {
  const [range, setRange] = useChoice("days", RANGE_IDS, "30");
  const [picked, setPerson] = useOption("person");
  const days = (RANGES.find((r) => r.id === range) ?? RANGES[1]).days;
  return { range, setRange, days, person: admin ? picked : "", setPerson };
}

/** The window's segmented control. */
export function RangeSeg({
  range,
  setRange,
}: {
  range: RangeId;
  setRange: (r: RangeId) => void;
}) {
  return (
    <div className="ap-seg" role="group" aria-label="Time range">
      {RANGES.map((r) => (
        <button
          key={r.id}
          aria-pressed={range === r.id}
          className={range === r.id ? "on" : ""}
          onClick={() => setRange(r.id)}
        >
          {r.label}
        </button>
      ))}
    </div>
  );
}

/**
 * What a tab counts, in words: whose notes, and over which runs or sessions. `days` is the window the server says it
 * applied (null: all of them); `what` names what the window cuts ("sessions", "runs and sessions").
 */
export function scopeText(person: string, days: number | null, what: string): string {
  const whose = person ? `the team's notes and ${person}'s` : "the team's notes and yours";
  const span = days ? `${what} in the last ${days} days` : `every one of their ${what}`;
  return `Counting ${whose}, ${span}`;
}
