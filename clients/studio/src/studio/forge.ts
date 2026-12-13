// Where a repository lives, GitHub or GitLab, as the engine and the connectors name it:
// - a GitHub repository is `owner/repo`; a GitLab project is its full path, `group/…/project`;
// - a skill's repository key (`repo-skills/<key>/<path>`) is GitHub's `owner/repo`, or GitLab's
//   `gitlab~<group with ~ for />/<project>`, since the engine reads a key's repository as two parts;
// - a session's PR names its GitLab instance (`host`) when it is a merge request.

export type Forge = "github" | "gitlab";

/** A skill repository key's forge, and its name as people know it: `gitlab~acme~platform/api` is `acme/platform/api`. */
export function repoOfKey(key: string): { forge: Forge; name: string } {
  if (!key.startsWith("gitlab~")) return { forge: "github", name: key };
  const rest = key.slice("gitlab~".length);
  const i = rest.lastIndexOf("/");
  if (i <= 0) return { forge: "gitlab", name: rest };
  return { forge: "gitlab", name: `${rest.slice(0, i).replaceAll("~", "/")}/${rest.slice(i + 1)}` };
}

/** The forge's name, in the words a page uses. */
export const forgeName = (f: Forge) => (f === "gitlab" ? "GitLab" : "GitHub");

const GITHUB_REPO = /^[\w.-]+\/[\w.-]+$/;
const GITLAB_PROJECT = /^[\w.-]+(\/[\w.-]+)+$/;
const HOST = /^[a-z0-9.-]+(:\d+)?$/i;

/** A repository's page: GitHub's for `owner/repo`, GitLab's on `host` for a project; none for a bare name. */
export function repoHref(repo: string, host?: string | null): string | undefined {
  if (host) return HOST.test(host) && GITLAB_PROJECT.test(repo) ? `https://${host}/${repo}` : undefined;
  return GITHUB_REPO.test(repo) ? `https://github.com/${repo}` : undefined;
}

/** A PR's page, or a GitLab merge request's (`host` named). */
export function prHref(repo: string, number: number, host?: string | null): string | undefined {
  const base = repoHref(repo, host);
  if (!base) return undefined;
  return host ? `${base}/-/merge_requests/${number}` : `${base}/pull/${number}`;
}

/** A PR's number as its forge writes it: GitHub's `#12`, a GitLab merge request's `!12`. */
export const prNumber = (number: number, host?: string | null) => `${host ? "!" : "#"}${number}`;

/** GitLab's mark (Simple Icons, CC0), a 24-unit square, for an `<svg viewBox="0 0 24 24">` beside a project's name. */
export const GITLAB_MARK =
  "m23.6 9.593-.033-.086L20.3.98a.851.851 0 0 0-.336-.405.875.875 0 0 0-1 .054.875.875 0 0 0-.29.44l-2.206 6.748H7.538L5.332 1.07a.857.857 0 0 0-.29-.441.875.875 0 0 0-1-.054.859.859 0 0 0-.336.405L.433 9.502l-.032.086a6.066 6.066 0 0 0 2.012 7.01l.011.009.03.021 4.976 3.727 2.462 1.863 1.5 1.132a1.009 1.009 0 0 0 1.22 0l1.499-1.132 2.462-1.863 5.006-3.749.012-.01a6.068 6.068 0 0 0 2.01-7.003z";
