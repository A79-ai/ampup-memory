// Which logs begin after the days asked for, and so hold nothing of them. The parser asks for each it has not read yet
// (build.mjs puts the question there).
import { closeSync, openSync, readSync } from "node:fs";

let end = Infinity;
/** From here on, a log that begins at `at` or later is left out. */
export function readUntil(at: Date) {
  end = at.getTime();
}

const head = Buffer.alloc(16 * 1024);

/** Whether every time written at the start of the log at `path` is past the end. A session resumed or forked into a
 * new file starts with the older one's records, times and all, so it is read. One that says no time there is too. */
export function beginsTooLate(path: string): boolean {
  if (end === Infinity || !path.endsWith(".jsonl")) return false;
  let text: string;
  try {
    const file = openSync(path, "r");
    try {
      text = head.toString("latin1", 0, readSync(file, head, 0, head.length, 0));
    } finally {
      closeSync(file);
    }
  } catch {
    return false;
  }
  const times = [...text.matchAll(/"timestamp":\s*"(\d{4}-\d\d-\d\dT[^"]{5,30})"/g)].map((m) => Date.parse(m[1]!));
  return times.length > 0 && times.every((t) => t >= end);
}
