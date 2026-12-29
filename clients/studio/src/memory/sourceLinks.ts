// Where a source record lives outside the memory: its reference as people say it and, where the source says enough,
// its link (a pull request on GitHub or GitLab, a Linear ticket, a Slack thread). Search's rows and an episode's page
// both read these.
import { transport } from "../transport";

/** Where an outside link opens, in words: `GitHub`, `Linear`. */
export const placeOf = (url: string) =>
  /github\.com/.test(url)
    ? "GitHub"
    : /gitlab\.com/.test(url)
      ? "GitLab"
      : /linear\.app/.test(url)
        ? "Linear"
        : /slack\.com/.test(url)
          ? "Slack"
          : "new tab";

/** A pull request's or ticket's reference and link from its source (`github:owner/repo#413`). */
export function refOf(source: string): { ref: string; url?: string } {
  const gh = /^github:([^#\s]+)#(\d+)/.exec(source);
  if (gh)
    return {
      ref: `${gh[1]} #${gh[2]}`,
      url: `https://github.com/${gh[1]}/pull/${gh[2]}`,
    };
  // GitLab numbers merge requests (`#!N`) apart from issues (`#N`). The source names no host: gitlab.com.
  const gl = /^gitlab:([^#\s]+)#(!?)(\d+)/.exec(source);
  if (gl)
    return {
      ref: `${gl[1]} ${gl[2] || "#"}${gl[3]}`,
      url: `https://gitlab.com/${gl[1]}/-/${gl[2] ? "merge_requests" : "issues"}/${gl[3]}`,
    };
  // A git commit read from a GitHub remote (`git:OWNER/REPO@SHA`); local-only repos (`git:DIRNAME@SHA`) get no link.
  const commit = /^git:([^/@\s]+\/[^/@\s]+)@([0-9a-f]{7,40})$/i.exec(source);
  if (commit)
    return {
      ref: `${commit[1]}@${commit[2]!.slice(0, 7)}`,
      url: `https://github.com/${commit[1]}/commit/${commit[2]}`,
    };
  // A Linear ticket, as its reader names it (`linear:<workspace url key>/<KEY-N>`).
  const lin = /^linear:([A-Za-z0-9_-]+)\/([A-Za-z][A-Za-z0-9]*-\d+)$/.exec(
    source,
  );
  if (lin)
    return {
      ref: lin[2] ?? source,
      url: `https://linear.app/${lin[1]}/issue/${lin[2]}`,
    };
  const slack = slackOf(source);
  if (slack) return slack;
  const i = source.indexOf(":");
  return { ref: i < 0 ? source : source.slice(i + 1) };
}

/**
 * A Slack thread's or message's link. A source that is one (`slack:https://acme.slack.com/archives/C0…/p…`) is
 * opened as it is; one that names the channel and the message (`slack:C0…:#general:1780614906.960459`,
 * `slack:<team>:thread:C0…:1780614906.960459`) only where the host names the workspace's URL.
 */
export function slackOf(source: string): { ref: string; url?: string } | undefined {
  const link =
    /^slack:(https:\/\/[^/\s]+\.slack\.com\/archives\/([A-Z0-9]+)\/p\d+)/.exec(
      source,
    );
  if (link) return { ref: `slack · ${link[2] ?? ""}`, url: link[1] };
  const named =
    /^slack:(?:[^:]+:thread:)?([CGD][A-Z0-9]+):(?:#([^:]+):)?(\d+)\.(\d+)$/.exec(
      source,
    );
  if (!named) return undefined;
  const [, channel, name, secs, micros] = named;
  const base = transport().slackWorkspaceUrl?.()?.replace(/\/+$/, "");
  return {
    ref: name ? `slack · #${name}` : `slack · ${channel}`,
    url: base ? `${base}/archives/${channel}/p${secs}${micros}` : undefined,
  };
}

/** A source without its last segment, as the memory groups source records (`/browse {op: "episodes"}`'s `groups`):
 * the channel a thread is in, the repository a pull request is in. Segments end at `:`, `/` or `#`. */
export function groupOf(source: string): string {
  const s = source.replace(/[:/#]+$/, "");
  const i = Math.max(s.lastIndexOf(":"), s.lastIndexOf("/"), s.lastIndexOf("#"));
  return i > 0 ? source.slice(0, i) : source;
}
