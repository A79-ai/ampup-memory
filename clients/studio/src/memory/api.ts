import { ApiError, transport, type Area, type RunEvent } from "../transport";
import { rememberNames } from "./format";
import type { Selection } from "./types";

export { ApiError };

/**
 * One call to the memory through the host's transport (`Transport.call`), which reads it as the caller: the
 * org is the transport's to place, the team and branch come from the selection.
 */
export function call<T>(
  sel: Selection,
  area: Area,
  body: Record<string, unknown> = {},
): Promise<T> {
  const p = transport()
    .call<T>(sel, area, body)
    .then((answer) => {
      rememberNames(answer, JSON.stringify([sel.org, sel.team ?? "", sel.branch ?? "main"]));
      return answer;
    });
  // One that failed may have done part of it.
  return onlyReads(area, body) ? p : p.finally(changed);
}

/** The ops that only read, of the areas that also change the memory; every other op of theirs is taken as a change. */
const READS: Partial<Record<Area, string[]>> = {
  skills: ["list", "get", "imported"],
  about: ["get"],
  learn: ["status"],
  trace_monitors: ["list", "firings"],
  trace_replay: ["open"],
  admin: ["activity", "advice_trail", "advice_status", "branch_diff", "contributors", "conversation", "user_facts", "held_list"],
  review: ["entity_owners", "list_proposals", "get_proposal", "entity_graph", "list_conflicts", "dream_decisions"],
};
const onlyReads = (area: Area, body: Record<string, unknown>) =>
  ["browse", "search", "me", "lessons"].includes(area) ||
  (area === "mcp" && body.method === "tools/list") ||
  !!READS[area]?.includes(body.op as string);

/** How many changes this page has made: a read begun before one isn't kept after it. */
let changes = 0;
/** After a change nothing read before it is shown again: a page opened next waits for its own read. */
export function changed() {
  changes++;
  kept.clear();
}

/**
 * An agent run told as it goes where the host streams it (`Transport.stream`): `on` gets each event, and the run
 * answers as `call` would. A host that doesn't stream answers it whole, with no events.
 */
export function streamRun<T>(
  sel: Selection,
  body: Record<string, unknown>,
  on: (event: RunEvent) => void,
): Promise<T> {
  const t = transport();
  const run = t.stream ? t.stream<T>(sel, "agent", body, on) : t.call<T>(sel, "agent", body);
  // Its tools may write.
  return run.finally(changed).then((answer) => {
    rememberNames(answer, JSON.stringify([sel.org, sel.team ?? "", sel.branch ?? "main"]));
    return answer;
  });
}

// The last answer to each read, for as long as the page is open: a pane opened again shows it at once
// while a fresh read replaces it, so going back to the Explorer doesn't wait on the memory again.
const kept = new Map<string, unknown>();
const KEEP = 300;
const keyOf = (area: string, body: Record<string, unknown>, sel: Selection) =>
  JSON.stringify([sel.org, sel.team ?? "", sel.branch ?? "main", area, body]);

/** The reads on their way: a second ask for one (two sections reading the root at once) waits on the first. */
const going = new Map<string, Promise<unknown>>();

function read<T>(
  area: "browse" | "search",
  body: Record<string, unknown>,
  sel: Selection,
): Promise<T> {
  const k = keyOf(area, body, sel);
  const on = going.get(k);
  if (on) return on as Promise<T>;
  const p = keep(k, () => call<T>(sel, area, body)).finally(() => going.delete(k));
  going.set(k, p);
  return p;
}

/** Whether a read was refused (not only failed or put off): what was read before it may no longer be the reader's. */
export const refused = (e: unknown) =>
  e instanceof ApiError && e.status >= 400 && e.status < 500 && e.status !== 408 && e.status !== 429;

/**
 * `load`'s answer, kept as `name` for the next time a page opens on it (`keptAs`): that page shows it at once while
 * it reads again. A read that is refused drops what was kept: the reader may no longer see it.
 */
export function keep<T>(name: string, load: () => Promise<T>): Promise<T> {
  const at = changes;
  return load().then(
    (data) => {
      if (at === changes) {
        kept.delete(name);
        kept.set(name, data);
        if (kept.size > KEEP) kept.delete(kept.keys().next().value!);
      }
      return data;
    },
    (e: unknown) => {
      if (refused(e)) kept.delete(name);
      throw e;
    },
  );
}

/** What was last kept as `name` (`keep`), if anything. */
export const keptAs = <T>(name: string) => kept.get(name) as T | undefined;

/** What `browse(req, sel)` last answered on this page, if it has. */
export const keptBrowse = <T>(req: Record<string, unknown>, sel: Selection) =>
  kept.get(keyOf("browse", req, sel)) as T | undefined;

/** Drops what `browse(req, sel)` last answered: the reader was refused it since. */
export const dropBrowse = (req: Record<string, unknown>, sel: Selection) => void kept.delete(keyOf("browse", req, sel));

export const browse = <T>(req: Record<string, unknown>, sel: Selection) =>
  read<T>("browse", req, sel);
export const me = <T>(sel: Selection) => call<T>(sel, "me");

/**
 * One search for everything (memstore's `/search`): what the query names, the facts and the items found by their
 * source text, each with its kind, and the kinds in order with how many of each. `options` are the route's own
 * (`kinds`, `start_date`, `end_date`), `{}` for none; `cursor` asks for the facts' next page.
 */
export const searchAll = <T>(
  query: string,
  options: Record<string, unknown>,
  sel: Selection,
  cursor?: string,
) => read<T>("search", { query, options, ...(cursor ? { cursor } : {}) }, sel);
/** What `searchAll(query, options, sel)` last answered on this page, if it has. */
export const keptSearchAll = <T>(query: string, options: Record<string, unknown>, sel: Selection) =>
  kept.get(keyOf("search", { query, options }, sel)) as T | undefined;

export { when } from "./format";
