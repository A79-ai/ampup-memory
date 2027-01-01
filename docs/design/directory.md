# The directory: design and threat model

The directory says who belongs to which org and team, which keys exist, and which identity provider each
org uses. This document is the reference for changing it. Read it before writing code that touches the
directory or authentication.

Code is cited as `file:function`, because line numbers go stale.

## Tables

| Table (`memory_system.`) | What it holds | Written by | Read by |
|---|---|---|---|
| `directory` | The log: one row per change (`at, actor, op, org, team, user, role, detail, version`). Rows are only ever appended, but for one removal: when an org's purge finishes, every `org.settings` change of a deleted org (its context and other settings) is dropped, and every snapshot replaced by a new one (`offboard::drop_deleted_settings`). | `Store::append_directory_with` (a CAS commit) | `Store::directory` (the fold), `Store::directory_events` (the whole log: audit, checks) |
| `directory_snapshot` | The log folded: `at, events, digest, format, state, taken_at, actor, seal` | `Store::directory_written` (every 500 changes), `/admin {"op":"snapshot"}` | `Store::fold_directory_from`, on a server's first load only |
| `key_usage` | When each key was last used: `sha256, org, name, at`. Kept apart from the log so the log stays small. | `server::flush_key_uses`, at most once per key per hour, through `Store::append_key_usage`, which writes no use of a key the directory (read then) no longer has in its org | `Directory::with_usage` (`show`, `apikey list`) |
| `audit` | Sign-ins, refusals, key use, each stamped with `org` and `org_created_at` (the incarnation) | `audit::Audit::flush` (every 60 s), through `Store::append_audit`, which writes no row of an org the directory (read then) no longer has as that incarnation (`audit::row_stays`) | `audit::collect`, `audit::collect_operator` |

## 1. The model

### Events

Each change is planned into events by `directory::plan`, and the events are folded by
`Directory::apply_events`. An event is written at version 1 unless an older engine would get it wrong:
then at the version that gave it its meaning (`SOURCES_VERSION`, `PURGE_VERSION`, `USERS_VERSION`,
`TENANTS_VERSION`). This engine reads up to `EVENT_VERSION = 7`; a row from before versions counts as 1. The fold stops at the first
change it can't read: a newer version, or an op not in `directory::OPS` at any version (`readable`,
`Folded::apply`). The `role` and `team` columns are set on `key.create` too, but the fold reads only
`detail` for keys.

| op | Fields used | Fold effect | Written by (`Change` / function) |
|---|---|---|---|
| `org.create` | org, detail = `{created_by, tenant}` when a platform makes it (version 7) | Adds the org if absent, with `created_at = at` (its incarnation). Removes the name from `purged`. Not folded while the name is `purging`, whoever wrote it. A platform's records `(platform, tenant) → org` in `tenants` and applies the platform's template. | `CreateOrg`; `tenants::plan_tenant` (a tenant's first request, `PUT /tenants/{id}`) |
| `org.delete` (version 2) | org | Removes the org. Adds the name to `purging`. Its verified-import keys go into `retired_keys`. | `DeleteOrg` |
| `org.purged` | org | Moves the name from `purging` to `purged`, and removes any tenant mapped to it. Its detail says why the org's folders weren't looked in, if they weren't; the fold doesn't read it. | `offboard::finish_org_delete` |
| `team.create` | org, team | Adds an empty team. | `CreateTeam`, `Sync` (for teams it names) |
| `team.delete` | org, team | Removes the team and its keys. Verified imports among them are retired. | `DeleteTeam` |
| `member.add` | org, user, role | Sets the role (`admin` or `member`; anything else counts as `member`). Clears `removed`. | `CreateOrg` (first admin), `AddMember`, `AddToTeam`, `Invite`, `Sync` |
| `member.remove` | org, user | Removes the membership and every team membership. Adds the user to `removed`, so a domain or a group won't bring them back. Clears the member's attributes. The planner writes a `key.revoke` with it for every key imported in the user's name there (`directory::import_revokes`). A forget writes it with the detail `forget` before it deletes anything (whether they are a member or not), so a server holding what they wrote for its next commit knows to drop it (`directory::forgotten`), and it sets their `forgot`, which an invitation doesn't clear; a plain removal has none, and what they wrote is kept. | `RemoveMember`, `Sync`, `offboard::forget_user` |
| `member.attrs` (version 7) | org, user, detail = `{email?, name?}` | Sets the fields given on the member's attributes. Skipped if they aren't a member. | `tenants::enroll` (a platform's request naming the user, when an attribute header differs) |
| `member.forget` | org, user, detail = `Forgotten` counts | Adds the user to the org's `forgotten`: a tombstone, used by `describe` and the audit, and by a tenant's member naming (a user forgotten there is another member if named again). Ends their `forgot`. | `offboard::forget_user` |
| `member.request` | org, user | Adds the user to `pending` (with `at`), unless they are a member. Grants nothing: `access` never reads `pending`. `member.add` and `member.remove` clear it. | `RequestJoin` (the person themselves, through `/admin` op `request_join`: `ampup-memory join`) |
| `member.decline` | org, user | Removes the user from `pending`. | `Decline` |
| `team.add` | org, team, user | Adds the user to the team, but only if they are a member and the team exists. | `AddToTeam`, `Invite`, `Sync` |
| `team.remove` | org, team, user | Removes the user from the team. The planner writes a `key.revoke` with it for every key of that team imported in the user's name. | `RemoveFromTeam`, `Sync` |
| `org.profile` | org, detail = `Profile` JSON | Sets the profile. JSON that doesn't parse clears it. | `SetProfile` |
| `auth.provider` | org, detail = `Provider` JSON or none | Sets the org's IdP. With no detail, it removes it. | `SetProvider`, `RemoveProvider` |
| `org.auth0` | org, detail = Auth0 Organization id (`org_…`) or none | Sets the org's `auth0_org`. With no detail, it unbinds it. | `CreateOrg` (with `auth0_org`), `SetAuth0Org` |
| `domain.add` / `domain.remove` | org, detail = domain, team | Adds the domain (with its join team) or removes it. | `AddDomain` / `RemoveDomain` |
| `group.map` / `group.unmap` | org, team, detail = group | Adds or removes the group's link to the team. | `MapGroup` / `UnmapGroup` |
| `key.create` | org, detail = `KeyDetail {name, sha256, team, role, expires_at, sources?, created_by, imported_from?, verified?, imported_user?}` (version 2 when it has `sources`) | Inserts the key by name, replacing any key with that name. A verified import (`imported_from` and `verified`) removes its sha256 from `retired_keys`. An import keeps the user it acted as (`imported_user`, or on older rows the user `imported_from` names). A detail that doesn't parse (an unknown role, say) is skipped. | `CreateKey`, `ImportKeys` |
| `key.revoke` | org, detail = key name | Removes the key. A verified import goes into `retired_keys`. | `RevokeKey` |
| `key.sources` (version 2) | org, detail = `KeySources {name, sources}` | Sets the key's source prefixes (empty: any source). A key not there is skipped. | `SetKeySources` |
| `platform.template` (version 7) | detail = `{platform, template: {settings, limits, schema?}}`, no org | Sets the platform's template, and each of its tenants' settings and limits again: what the tenant's org sets itself wins over the template (`Org::inherit`). | `tenants::plan_template` (`set_tenant_template`) |
| anything else | | Stops the fold, as a change of a newer version does | |

The fold also keeps state that belongs to no single org: `retired_keys`, `purging`, `purged`, and each
org's `removed`, `forgotten` and `created_at`, and for each team name when it was last purged (`team_purged`) and first
made again since (`team_since_purge`, which `team.delete` keeps and `team.purged` clears), and the claims of team purges not ended (`team_purges`). Snapshots keep all of it (`SnapOrg`, `SnapKey`,
`Directory::snapshot_json`). `SNAPSHOT_FORMAT` is 25 (an imported key's user is kept since 9; since 10 an `org.create` while the name is purging isn't folded, and an unknown op stops the fold; since 15 it keeps the platforms' `templates`, the `tenants` mapping, each org's `tenant`, its members' `attrs` and its `forgotten`, and each org's own settings and limits apart from what it inherits; since 22 it keeps `team_since_purge`; since 23, `team_purges`; since 24, each org's `forgot`; since 25, whether each of those came to its end).

### Tenants

A **platform key** (a keys-file row with `"platform": "<name>"`) serves many tenants. Every request names one
(`x-memstore-tenant`, and optionally `x-memstore-user`); the first request naming a tenant makes its org,
`<slug>_<base32(sha256(platform \0 tenant))[:16]>`, through the directory compare-and-set (two replicas racing
make one), and the first naming a user enrolls them as a member, `u<hash>@<org>.members.invalid`. The
platform is its name (`created_by = platform:<name>`): a rotated key with the same name reaches the same tenants.
Resolution goes through `tenants`, never the name: a tenant renamed later keeps its org. Code:
`people/tenants.rs` (planning), `server/tenants.rs` (headers, routes, ACL translation).

- **A tenant deleted and named again** gets an org of a name never held before: the first of `<base>`,
  `<base>_2`, `<base>_3`, … that is no org and isn't `purging` or `purged` (`tenants::org_name`). Nothing a cache
  keyed by org name holds (on this server or another) can be served to it. The request that wins the CAS making
  it purges what is left under the previous name (a write a server made before it saw the delete), after the
  commit; a request that lost makes nothing and purges nothing.
- **Member names have generations.** A user's member name hashes their platform id (generation 0) or the id and
  a generation (`user \0 g`). `forget` writes `member.forget`, which adds the name to the org's `forgotten`; the
  user named again is enrolled under the next generation's name, so no ACL entry, closure or row written for the
  forgotten name reads as them. A user an admin removed (`member.remove` without `member.forget`) isn't enrolled
  again by being named: the request is refused, 403 `member_removed`.
- **Forget from a platform** deletes what the member wrote, as any forget does, and also every episode the
  platform ingested whose ACL entries all name that member (`offboard::forget_in_with`, `sole_reader`). An
  episode shared with someone else stays; the forgotten name in its ACL reads as no one (above). The member's
  `member.attrs` events stay in the append-only directory log (readable by the operator and the catalog owner
  only), but the fold drops their attributes on `member.remove`, so no `show` serves them.
- **Templates.** A platform sets its own template's settings and schema; `limits` (they spend the deployment's
  budget), the models, `train_log`, `advice_traces` and turning `open_traces` on are the operator's, and a platform's `clear` resets only
  what it may set. Values are checked as `SetSettings` checks them (`directory::check_values`). A template schema
  (a built-in, by name) is given, `if_unset`, to any of the platform's tenants that has none, on that tenant's
  next request on each server: one look per org and schema name per server process.

### Invariants and where each is enforced

`plan` runs inside the CAS (`Store::append_directory_with`), so each check below is made against the
directory as it is when the change commits. The fold does not re-check them.

| Invariant | Enforced in |
|---|---|
| Org, team and key names match `[a-z0-9_]`, with single underscores, at most 48 characters | `lib.rs:check_name`, called from `plan` |
| Org names are unique, and a name can't be re-created while it is `purging` | `plan` (`CreateOrg`) |
| Team names are unique within an org. Key names are unique within an org. | `plan` (`CreateTeam`, `CreateKey`, `ImportKeys`) |
| **One identity per key.** A sha256 names at most one directory key across all orgs. | `plan` (`CreateKey`: "already in use"; `ImportKeys`: "under another name") |
| At authentication, a hash that matches two keys names neither. Keys are compared in constant time. | `tokens.rs:org_key_caller` |
| A new key is none of the file keys known where it is made: the server's keys file, or with `--direct` the catalog owner's `AMPUP_MEMORY_API_KEYS` (unreadable: the change is refused). | `plan` (`CreateKey`, `Actor::file_keys`); `cli.rs:direct_file_keys` |
| The server hashes a new key. A client never names a hash. | `Change::CreateKey { key: NewKey }`; `directory_change` refuses a `sha256` field |
| One bearer, one caller. An admin file key is always the file's. Any other bearer a directory key holds is that key, on every server, whatever a keys file says. A non-admin file key no directory key holds is bound to no org: it reads its server's own scope only (`Directory::resolve` refuses it any org, `Directory::access` and `vouched` give it none), and a server with `AMPUP_MEMORY_DIRECTORY=required` refuses it. | `server/mod.rs:request_principal` (the `Identity::Token` arm: `bound_to_none`); `Directory::resolve` |
| An import's rows are the keys file's: through a server, its own file's rows with the ids asked for (an id it doesn't hold is refused; the request's sha256, user, groups and admin are never used); with `--direct`, the catalog owner's file. A keys file's hashes can be read without holding its keys, so a row from anywhere else could capture a key's requests. | `directory_change` (the fill by id, `file_key_callers`); `cli.rs` (`apikey import --from`) |
| Only the operator imports (`superuser`: an admin key, or the catalog owner with `--direct`; and the writer's own import, as `server:keys-file`). Not an org's admin, not a file key. Imports skip the org-admin gate. | `plan` (the import gate at the top) |
| An import gets no more than its user has: no admin rows, no groups, and the user must reach the scope through the server's sign-in (never an org that requires its own provider). It keeps no more than its user has: removing the user from the org, or from the key's team, or forgetting them, revokes the key in the same commit (its file twin then reads its server's own scope only, and nothing where the directory is required), and a key whose user is no longer a member there reads nothing, whichever planner removed them. | `plan` (`ImportKeys`, `import_revokes`); `offboard::forget_user`; `Directory::access` |
| A non-admin file key becomes a directory key on its own only as one reading just what its user reads: on a server that reads every request through the directory (`AMPUP_MEMORY_DIRECTORY=required`), a key holding no groups (and whose user the server gives none), whose user is a member of exactly one org and of none of its teams, and whose id names no key there already. It is then the writer's import of its own keys file's row, as a `writer` key of that org, planned in the CAS like any import. A key already imported, a hash that was ever a directory key (a `key.create` in the log: revoked since), or another directory key's hash is never imported. Every other key is refused there and named in an `ALERT` line. | `server/file_keys.rs` (`fate`, `ever_directory_keys`, `pass`: the writer lease); then `plan` (`ImportKeys`) |
| A key reads its own scope only. A team key never gets its org's scope. A key is served only while the fold still has it under that hash. | `Directory::access`, `Directory::resolve` |
| A team's memory is its members' only, the org's admins included, but for its org's `reads` setting (the operator's): where an org's memory reads a team, a person of the org signed in (never a key) may also open that team on a read route, read only, as their search already finds it through the org; they write nothing there. | `Directory::resolve_reading` (`server/mod.rs:select_scope`), `Directory::reads_only` |
| `reader` never writes, and `ingest` never reads (the org's own ingest key, its connector, also lists its skills' revisions to open PRs for, says what came of them, and adds what became of a PR to the org's sessions that link it, reading back only a count) | `SignIn::may_write`, `SignIn::may_read`; the route gates in `server/mod.rs:handle` |
| A `directory` key is org-wide, never imported, reads and writes no memory, and changes only its own org's non-admin members and its teams. It deletes no team holding admin-made config (team keys, team settings, group mappings, domains joining people to it) | `plan` (`CreateKey`, `ImportKeys`, `directory_key_may`); `directory_change` (`DIRECTORY_KEY_OPS`); `server/mod.rs:handle` (every other route); `Directory::resolve` |
| An org's own IdP vouches for that org only. An org with a `required` provider takes no other sign-in, a person's or a service's: not the server's IdP, Auth0, a gateway (IAP, a Google ID token, Snowflake), an app JWT (a file key reads no org at all). Only its own provider's sign-ins and its own directory keys (which its admins make) get in. | `Directory::vouched`, `Directory::access` (keys first); `tokens.rs:authenticate_any` (`orgs`) |
| Closure groups (`/closure`, the team csv) are pushed for a bare email, so they apply only to a sign-in whose email the deployment vouches for: the server's IdP, the Auth0 tenant's own connections, an app JWT, a gateway, a key. A sign-in through an org's own IdP (or an Auth0 Organization's enterprise connection), which says what the email is, gets none. The disabled list applies to every sign-in. | `server/mod.rs:request_principal` |
| User ids and IdP emails fold ASCII letters only, as `acl.rs` does: an address that only Unicode case rules fold into a member's (a Kelvin sign for `k`) is someone else. An id stored with other letters matches only that spelling. Forgetting a person also takes what was written under the Unicode-folded spelling of their id. | `directory.rs:user_id`, `forgets`; `oidc.rs:email_of`; `lib.rs:remembered_by` |
| An org's whole view (`show`: members, teams, keys, provider, domains, requests) is its admins' (signed in as a person, not a file key in an admin's name), its directory key's and the operator's. Any other member sees themselves (their role, their teams), the people in their own teams with their roles (who they share a memory with; widened from themselves alone, which O8 of the October review had set), and the org's profile: never the org's other members, its other teams or others' keys. | `server/mod.rs:directory_change` (`show`); `Org::member_view` |
| An IdP client (issuer and client id) belongs to one org. It is never the server's own client. | `plan` (`SetProvider`); `directory_change` |
| An Auth0 Organization belongs to one org. At authentication, one held by two orgs binds neither. The operators' Organization binds no org. Only the operator (an admin key, the catalog owner, or an Auth0 operator) binds or unbinds an org; never its admins. | `plan` (`owner_only`, `auth0_free`); `Directory::auth0_bound`; `directory_change` (the operators' Organization) |
| An Auth0 token counts only in the org bound to its `org_id`, as both the 5 s view (`DirectoryAuth::auth0_orgs`, `via.orgs`) and the 1 s fold say, never in an org that requires its own provider, and only for a member (by the token's verified email; an org's domains admit no one through Auth0). No `org_id`, through one of the platform's own connections (Google, the tenant's database, passwordless): the directory's member wherever it lists them, like an MCP client's access token (`ampup-memory join` signs in as the person, then asks which orgs are theirs). No `org_id` through an enterprise connection, or an `org_id` no org is bound to: signed in, bound to no org. The operators' Organization's tokens are bound to no org. An org that sets `require_mfa` or `require_sso` takes only a sign-in into it (its Organization's token, with `require_mfa` one that says it passed MFA: `amr` or the tenant's `https://memstore/mfa` stamp; or its own provider's), on every request: no sign-in that names no org, whoever's, and no personal key made from one it wouldn't take now (`ServiceKey::minted`). Set only on an org with an Organization or its own provider; written at `SIGNIN_VERSION`. | `tokens.rs:Auth0::caller`, `passed_mfa`; `Directory::vouched`, `signed_in_to`, `key_meets`; `plan` (`SetSettings`) |
| The Auth0 tenant is its own checker: a token from its issuer for one of its client ids is checked by it alone. The tenant is never the server's own provider, and the app JWT's audience is never one of its client ids (start refused). An org's provider can't name the tenant's issuer, and one that does vouches for no one. | `TokenAuth::is_auth0`, `with_auth0`, `authenticate_any`; `directory_change` (`SetProvider`) |
| An Auth0 operator, or a super admin signed in as themselves, makes `CreateOrg`, `SetAuth0Org`, `AddMember`, `RemoveMember`, `Invite`, `SetSettings` (any setting of the org or a team, models, training log and reads included), and `CreateKey` / `RevokeKey` of `ingest` keys, as an admin key would (any org, any member role, rebinding included), and reads every org's `show`; nothing else an admin key may do. An admin they make, themselves included, then holds the "own" column there. `/me.admin` says true for them; nothing else reads it. | `Change::operators` (from `plan`, inside the CAS: a revoked key's role is read there); `directory_change` (`show`); `SignIn::operator` |
| A client secret is never stored in plain text, and an `env:` secret names only its own org's variable | `plan` (`SetProvider`); `directory::seal_secrets`; `secret.rs:protect` |
| A provider with a client secret declares its client type. A confidential client's secret is never taken, and never served even if the directory holds one. | `directory::client_type_problem` (from `seal_secrets` and `plan`); `server/mod.rs:protected_resource`; `directory_secrets_check` |
| The server fetches from an org's provider only over https, from public addresses, pinned to the vetted address, with every redirect hop vetted. Failures read the same. | `auth/fetch.rs` (`FetchPolicy::Vetted`); `tokens.rs` (`check_issuer`, `org_issuer`) |
| A domain belongs to one org. Public mail domains are refused. An org admin may add only their own email's domain, proven through the server's IdP. | `plan` (`AddDomain`) |
| An admin can't remove their own admin role | `plan` (`keeps_me`) |
| Changes apply in commit order: each is stamped after the last change it was planned against | `append_directory_with` (`start = max(now, last_at + 1)`) |
| No commit is planned against a stale directory. A CAS conflict re-reads and re-plans the change, up to 50 times. A commit whose answer was lost is detected. | `append_directory_with`; `ensure_directory_cas` (Iceberg's automatic retry is set to 0) |
| A change of a newer version, or of an op this engine doesn't know, is never folded. While the fold is blocked, no one is signed in (no key, no person, no admin key), writes and snapshots are refused, and the server reports not ready. | `Folded::apply`; `server/mod.rs:sync_closures` (from `request_principal` and `require_admin`); `append_directory_with`; `snapshot_directory`; `/ready` |
| A snapshot is loaded only if its format is current, it is not dated in the future, and its event count matches the log. On a first load, it is used without reading the log before it only if this server's `AMPUP_MEMORY_SECRET_KEY` sealed it. Any other snapshot is checked against the log (count, digest, state) and the log is replayed; one that doesn't match is refused with an alert. | `Store::directory_snapshot`; `Store::fold_directory_from`; `Snapshot::sealed`; `directory::snapshot_problems` |
| Audit rows belong to one incarnation of an org, the one the fold names | `server/mod.rs:member_org` and `key_caller` (the stamp); `audit::collect` (the filter, from `Org::created_at`) |

### An org's lifecycle

```
(absent) --org.create--> live --org.delete--> purging --purge_org, then org.purged--> purged --org.create--> live (new created_at)
```

| State | What is refused or done | Where |
|---|---|---|
| live | Normal operation. `created_at` names this incarnation. | `apply_events` |
| purging | Nothing is served. Every key, provider and member is gone. `CreateOrg` is refused, and an `org.create` some other planner wrote is not folded. Running `DeleteOrg` again finishes the purge. An engine from before purging stops at the `org.delete` (version 2), so it can't plan the name again. | `plan` (`CreateOrg`, `DeleteOrg`); `apply_events` (`org.create`); `PURGE_VERSION`; `directory::apply` |
| purged | The memory is gone. Its `org.settings` changes are gone from the log, and the snapshots that held them replaced. A lagging replica may still have written to it. `CreateOrg` purges the namespaces again before creating. `DeleteOrg` runs again, for what is left in the org's folders: it writes `org.delete`, so the name is in `purging` until that is done. | `plan` (`DeleteOrg`); `directory::apply` (`purge_memory`, before `append_directory_with`) |
| re-created | This is a new org. Old audit rows and old changes are hidden from it. | `audit::collect` (the incarnation filter) |

Making a purged team's name a team again, by `CreateTeam` or by an import (`Sync`), deletes what is under the name before
the team is made or anyone is added to it. That holds only for a name whose last end was a purge
(`Org::team_is_purged`): not for a team that is there, nor for one deleted keeping its memory. An import whose delete
fails leaves that team out, applies the rest and names the team in `left_out`; it takes no one out of a team or the org
for it, and the next import makes the team (`directory::apply_or_leave`).

What a server holds in its memory is tied to whose it is, apart from any delete: each visibility state carries the
`Org::since` and `Org::ledger_since` it was built under (`Store::own_since`), and is served, or added to, only while the
directory this server holds gives the same. A commit older than the team is never added to one. When an org's `since`
moves, the tables held of it are let go too. The directory that lets a new member in is the one these are read from, so
no request is served what was held from before the team or org its caller joined.

### One purge of a team at a time

`purge_team`, making a purged team again (`CreateTeam`, `Sync`) and the nightly retry each delete what is stored under
a team's name. Each holds two things while it does (`team_purge.rs`):

- **The claim** says whose purge it is: a `team.purged` row whose detail is `{"claim": id}`, in the CAS commit that
  finds the team gone or takes it out. Only `{"done": id}` with the same id ends it. A purge that takes over writes a
  claim of its own, and the old id then ends nothing.
- **The lease** says whether that purge still runs: a task lease with a heartbeat (`writer::Turn`). It is checked before
  each table, and a delete under way is dropped once the lease is lost.

The fold reads them like this:

| Row | Effect |
|---|---|
| `team.purged` with a claim | The team's memory is purged from here, and the claim is open |
| `team.purged` with a done | Ends the claim of that id, and is a purge like the row before it. It is only committed on an open claim, so the team is gone |
| `team.purged` with no detail (written before claims) | A purge, with no claim |
| `team.create` | Ends an open claim: only a server from before claims makes a team over one |

While a claim is open, `plan` refuses `CreateTeam` with a 503, `code: team_purging` and a `Retry-After`. `Sync` leaves
that team out, applies the rest and names the team in `left_out`; it takes nobody out of a team or the org for it, and
the next import makes the team. A remake commits its done row before its `team.create`, both in one commit.

A server from before claims folds a claim and a done alike as a purge. In a remake the done row comes first, so that
server too ends with a team made after its purge.

The nightly retry deletes in these states only. It reads the directory fresh, and again as its claim commits:

| State of the name | The retry |
|---|---|
| The team is there | Nothing |
| Gone, its memory kept (never purged, or made again since the last purge) | Nothing |
| Gone, a purge ended it last, claim open, lease held | Nothing: that purge is running |
| Gone, a purge ended it last, claim open, lease free or without a heartbeat | Finishes the purge |
| Gone, a purge ended it last, no claim, something stored under the name | Counts it for the org's log line. Deletes it only with `AMPUP_MEMORY_PURGE_TEAM_LEFTOVERS=on` |
| Gone, a purge ended it last, no claim, nothing stored | Nothing |

It takes at most 20 teams a night, uses the same purge as `purge_team`, writes an audit row that says it is a retry, and
counts failures in `memstore_team_purge_retry_failures_total`. A purge or a retry that stops partway, or whose end
can't be recorded, is in the audit too, as unfinished.

`finish_team_purge` is `purge_team` run again by a person after it stopped, on the retry's condition: the last thing
that ended the name is a purge, by the directory its claim commits on. It deletes nothing where the team is there, or
was made since and deleted keeping its memory: 409, `code: team_not_purged`. With `dry_run` it answers whether a purge
of the name is still open (`purging`) and changes nothing. It is an op of its own, so a server that doesn't know the
condition refuses the request.

A purge ends, and its claim with it, only once nothing of the team's is left in storage:

1. While the catalog still lists a table, every file in its location is deleted but its metadata files
   (`*.metadata.json`), and the location is listed again. Anything else left, or any failure, stops the purge with the
   table still listed, where the next run finds it. Nothing is deleted at a store's root, at a location the ledger is
   in, or at one that holds another table.
2. The table is dropped, without purge: the engine has deleted its files. BigLake's drop leaves the files, and its
   REST delete doesn't support purging data.
3. The table's metadata files are deleted.
4. The team's folder is listed until it is empty, and any file in it deleted: only under the lease, and while the
   directory holds this purge's claim. The folder is read off where the ledger is (`offboard::namespace_folder`):
   `<warehouse>/<ns>/<table>`, with or without one more part of the catalog's own after it, or
   `<warehouse>/<prefix><ns>.db/<table>` on Glue.

A catalog that puts tables elsewhere (Snowflake, Databricks), or lends credentials for one table at a time, has no
folder the engine can look in, and a purge says so in its answer, its audit row and the log. An org's delete does step 4
too, for its own namespace and that of every team the log names, under a lease of its own (`purge:org:<org>`) and while
the name is in `purging`, so no org of the name can be made meanwhile. A catalog no lease can be kept on has no step 4,
nor has an org's clear, whose memory is there again at once: the text of a write that failed after the tables were
dropped, but not while the namespace was gone, then stays until the org is cleared again or deleted. Without it, step 3 failing can leave a dropped table's
metadata files with nothing to find them by. They hold no row's values: the table's columns,
its properties, and its snapshots' ids, times and counts. They do hold its location, which can name the org and the
team. The failure is logged, and counted in `memstore_purged_table_metadata_left_total`.

A read under way fails on a manifest or a data file that is gone: it isn't answered from part of a table. An episode
whose body is gone reads as deleted.

What this doesn't cover:

- A request the storage or the catalog received before the lease was lost, and carries out after another purge took
  over and the team was made again. A catalog's drop names a table, not a version of it.
- A server from before claims, which makes a team while a claim is open. Upgrade every server in the same rollout.
- A catalog no lease can be kept on. There `purge_team` goes ahead by its claim, one at a time on each server but not
  between servers; the retry doesn't run, and a team isn't made while a claim is open. `CreateTeam` then answers 409
  with `code: team_purge_unfinished`, which says to run `purge_team` again, and so does an import's `left_out`. Several servers with no lease
  aren't fully covered.

## 2. Who may write each event

Callers are the ones in the review's threat model. In the table, ✓ means allowed, ✗ means refused, and
"own" means within the caller's own org. A member column with ✗ also covers an outsider.

- **Admin** is an org admin who is a person: they signed in through the server's IdP, an app JWT, or a
  gateway such as IAP, Snowflake or a Google ID token. In an org that requires its own provider, only
  through that provider (the **Org IdP** column).
- **Org IdP** is what an org's own IdP can do. It controls the email claim, so it can sign in as any
  member or admin *of that org*.
- **Keys** are directory keys (`reader`, `writer`, `ingest`). They are all refused the same way, at the
  top of `directory_change`.
- **Dir key** is a `directory` key (a SCIM bridge's). `directory_change` lets it send `DIRECTORY_KEY_OPS`
  only, and `plan` (`directory_key_may`) holds it to its own org, to members who aren't admins, and to the
  key still being in the directory.
- **File key** is a non-admin key from `AMPUP_MEMORY_API_KEYS` that no directory key holds. It is bound to no org, so it reads its server's own scope and nothing of any org: every org column below is ✗ for it.
- **Platform** is a platform key acting in its own tenants only (`Org::platform` is its name; `access` gives it
  nothing else, `platform_may` holds its changes to its own tenants, `offboard::may_manage` its forgets). It
  reaches no `/admin` op but `show` of the tenant it names and its own template; its requests run as the
  tenant's member it names (or the tenant's service identity) and may select no org, team or scope.
- **Operator** is the admin file key, or the catalog owner using `--direct`. For a directory change,
  `superuser` is true only for these two.
- **Auth0 op** is a person signed in through the platform's Auth0 tenant (`AMPUP_MEMORY_AUTH0_ISSUER`) for
  the operators' Organization (`AMPUP_MEMORY_AUTH0_OPERATORS_ORG`): `SignIn::operator`, never `superuser`.
  In an org it selects it reads every episode some reader may (`Principal::reading_all`, `auth::READS_ALL`), never
  one whose ACL holds only entries no reader holds (`auth::no_reader`: a forgotten episode); its sign-ins and reads
  are audited under no org (the operator's view), not the org's.
- **Super admin** is a person listed in `AMPUP_MEMORY_SUPER_ADMINS` (comma-separated emails, none by default), signed in
  as themselves through the platform's Auth0 tenant by one of its own connections with a verified email (never an
  Organization's enterprise connection, never a key): `SignIn::super_admin`, never `superuser`. They are an admin of
  every org (`Directory::access`), keeping their teams where they are a member, and in an org they select they read
  every episode some reader may, as an Auth0 op does; their sign-ins and reads stay in that org's audit. They make the
  changes an Auth0 op makes (`Change::operators`). For the platform's engineers debugging.
  The operator's admin key, in an org it selects on the routes that only read (the server's `operator_key_reads`),
  reads as the org's admins do, not every episode, the org's scope only; its reads are audited the same way.
  A person signed in through Auth0 for an org's Organization is a Member or Admin of that org only.
- **Catalog write** is anyone with write access to `memory_system`. It bypasses every check, because it
  appends rows itself.

| Change (events) | Anon | Member | Admin | Org IdP | Keys | Dir key | File key | Platform | Operator | Auth0 op | Catalog write | Check lives in |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `CreateOrg`, `DeleteOrg` (`org.create`, `org.delete`, `org.purged`) | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | its own tenants: `org.create` on a tenant's first use, `DeleteOrg` by `DELETE /tenants/{id}` | ✓ | `CreateOrg` only | ✓ | `plan` (`owner_only`) |
| `SetAuth0Org`, `CreateOrg` with `auth0_org` (`org.auth0`) | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✓ | ✓ | ✓ | `plan` (`owner_only`, `Change::operators`, `auth0_free`); `directory_change` (not the operators' Organization) |
| `CreateTeam`, `DeleteTeam`, `AddMember` (role `member`), `RemoveMember`, `AddToTeam`, `RemoveFromTeam` | ✗ | ✗ | own | own | ✗ | own, never an admin (not adding, demoting or removing one); `DeleteTeam` only of a team with no keys, team settings, group mappings or domains | ✗ | `AddMember` (role `member`) of a user it names in its own tenant, on first use, never one an admin removed; `RemoveMember` only through `forget` | ✓ | `AddMember`, `RemoveMember` only (any org) | ✓ | `plan` (`is_admin`, `directory_key_may`); `directory_change` (refuses other keys) |
| `SetTeamAdmin` (`team.add` with role `admin` or `member`: a team's admins; a plain `team.add` leaves it, `team.remove`, `member.remove` and `team.delete` end it) | ✗ | ✗ | own, of someone in the team | own | ✗ | ✗ | ✗ | ✗ | ✓ | ✗ | ✓ | `plan` (`is_admin`; the user is in the team) |
| `SetSettings` of a team's `context` and nothing else (`org.settings` with the team) | ✗ | that team's admin only (`is_team_admin`: a person in the team, no viewer, not a key), their own team's | own (any team they read; any setting) | as whoever it signs in | ✗ | ✗ | ✗ | ✗ | ✓ | ✓ (any org) | ✓ | `plan` (`team_context`, else `is_admin`) |
| `AddMember` (role `admin`), `Invite`, `Sync`, `SetProfile` | ✗ | ✗ | own | own | ✗ | ✗ | ✗ | `SetProfile` of a tenant it makes, once, as it is made (its name as the description) | ✓ | `AddMember`, `Invite` only (any org) | ✓ | `plan` (`is_admin`, `directory_key_may`; a provisioner key's `Invite` of one plain member no admin removed, into an org with `open_traces` on: `provisioner_may`); `directory_change` (refuses other keys) |
| `RequestJoin` (`member.request`) | ✗ | n/a (a member already: refused) | n/a | ✓ for themselves, with a verified email | ✗ | ✗ | ✗ | ✗ | ✓ | ✗ | ✓ | `plan` (`asks`: a person with a verified email, for themselves only; never in a workspace); `directory_change` (refuses keys) |
| `Decline` (`member.decline`) | ✗ | ✗ | own | own | ✗ | ✗ | ✗ | ✗ | ✓ | ✓ (any org) | ✓ | `plan` (`is_admin`, `Change::operators`) |
| Approval link (`server/join.rs`: `Invite` as the admin it was mailed to) | ✗ | ✗ | own, holding the link mailed to them (sealed under `AMPUP_MEMORY_SECRET_KEY`, 7 days, one request) | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | `join::approve` (the token opens, the request still waits, then `plan` as that admin: one removed since approves nothing) |
| `SetProvider`, `RemoveProvider` (`auth.provider`) | ✗ | ✗ | own | own (it can replace itself) | ✗ | ✗ | ✗ | ✗ | ✓ | ✗ | ✓ | `plan`; `directory_change` (`check_issuer`, not the server's client) |
| `AddDomain` | ✗ | ✗ | own, for their own verified email domain, through the server's IdP only | ✗ | ✗ | ✗ | ✗ | ✗ | ✓ (any domain) | ✗ | ✓ | `plan` (`proven`) |
| `RemoveDomain`, `MapGroup`, `UnmapGroup` | ✗ | ✗ | own | own | ✗ | ✗ | ✗ | ✗ | ✓ | ✗ | ✓ | `plan` |
| `CreateKey`, `RevokeKey` (`key.create`, `key.revoke`) | ✗ | ✗ | own | own | ✗ | ✗ | ✗ | ✗ | ✓ | `ingest` keys only (any org) | ✓ (any hash) | `plan`; `directory_change` |
| `SetKeySources` (`key.sources`): an ingest key's source prefixes | ✗ | ✗ | own | own | ✗ (not even on itself) | ✗ | ✗ | ✗ | ✓ | `ingest` keys (any org) | ✓ | `plan` (`key_sources`); `directory_change` (refuses keys) |
| `ImportKeys` (`key.create` with `imported_user`) | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✓ (the rows are the server's own keys file's, by id, or the owner's with `--direct`); the server holding the writer lease, for its own keys file's rows, as `server:keys-file` (§1) | ✗ | ✓ | `plan` (the import gate); `directory_change` (the fill by id); `file_keys::fate` |
| `forget_user` (`member.remove`, `member.forget`) | ✗ | ✗ | own, as a person, not themselves | own | ✗ | ✗ | ✗ | its own tenants (`POST /tenants/{id}/users/{user}/forget`), also deleting the episodes it ingested that only that member reads | ✓ (every org) | ✗ | ✓ | `offboard.rs:may_manage`, `forget_user`: checked again inside the `member.remove` CAS, against the directory read fresh before each scope's memory is deleted, and inside the `member.forget` CAS. A caller who loses the right partway is refused there: the person is out of the org, no scope is half-forgotten, and someone who may can run it again to finish. |
| `purge_team`, `finish_team_purge`, its dry run too (`team.delete`, `team.purged`) | ✗ | ✗ | own, as a person | own | ✗ | ✗ | ✗ | ✗ | ✓ | where the org holds them as an admin: own | ✓ | `offboard.rs:may_manage`, for both by the same call: against the directory read fresh, and again inside the claim's CAS, with `finish_team_purge`'s condition |
| `set_schema` (a ledger commit, not a directory event) | ✗ | ✗ | own | own | ✗ | ✗ | ✗ | the template's built-in schema on a tenant of its own that has none (`if_unset`): as it is made, or on its next request on each server | ✓ | ✗ | ✓ | `directory_change` |
| Read `show` (with `fields`, the same view, those fields only) | ✗ | own: themselves only | own | own (as whoever it signs in) | ✗ | own | ✗ | the tenant it names | all | all | — | `directory_change` |
| Read `standing` (an org's limits, from the directory) | ✗ | ✗ | own | own (as whoever it signs in) | ✗ | own | ✗ | where `show` gives it the org's limits | all | all | — | `directory_change`: whoever `show` gives the org's whole view (with its limits) to |
| Read `orgs` (every org: its name, member count, admins and Auth0 org) | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✓ | ✓ | — | `directory_change` |
| Read the org's audit; `export_org` | ✗ | ✗ | own | own | ✗ | ✗ | ✗ | ✗ | ✓ | ✗ | — | `directory_change`; `offboard.rs:may_manage` |
| Read and review the dream's decisions (`dream_decisions`, `undo_dream_decision`, `dismiss_dream_decision`, `apply_dream_decision`) | ✗ | those the dream made over their own memory for them alone (a person signed in, no viewer), and with the org's `member_decisions` on, those over what the team reads that rest on their own notes or on what they alone own (`theirs`), until someone else decided them; never the org's view, the passes' outcomes or a pass | own: with `view` `mine` (the default) those resting only on facts they read as a member; with `view` `org`, and to undo, dismiss or apply one, the whole org's, whoever's memory each rests on (private notes included: what each decided and the facts it rests on) | own (as whoever it signs in) | ✗ | ✗ | ✗ | ✗ | ✗ | where the org holds them as an admin: own | — | `server/dream_review.rs` (`handle`: `is_admin`, else `Decision::is_of`; `reader_of`) |
| Share a note of one's own with the team, or take it back (`share_note`) | ✗ | own: with the org's `member_decisions` on, a note they wrote that only they read (a person signed in, no viewer; never a session's note) | own, as a member | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | — | `server/note_share.rs` (`handle`) |
| Read the operator's audit; `snapshot`; `check_directory` | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | admin file key only for the operator's audit | ✗ | — | `directory_change` |
| `/ingest`, `/acl`, `/closure`, `/team`, `/metrics` (public port) | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | `/ingest` into the tenant it names, ACLs translated | admin file key | ✗ | — | `server/mod.rs:require_admin` |
| `POST /sessions/prs`: what became of a PR, added to the sessions that link it (no directory event; a session row) | ✗ | their own sessions | their own sessions | the sessions of a member it signs in | a writer key: its user's own; a recorder key: the member it names in `x-memstore-as`; the org's own `ingest` key (no team's, in the org's memory, acting for nobody): every session of the org's memory that links the PR, whoever's, answered with a count only; a team's `ingest` key, another org's, or any with `x-memstore-as`: ✗ | ✗ | its user's own, in its server's scope | the tenant member's own | its own (none) | its own | — | `server/mod.rs:org_connector` (`handle`'s ingest-read gate and the sessions route); `sessions::pr_event` |
| `SetSettings` of `open_traces` (`org.settings`): the org's members read each other's transcripts, unnamed, those a member's own `ingest` key sent while it is on included; no advice is learned | ✗ | ✗ | own: `false` only | `false` only (as whoever it signs in) | ✗ | ✗ | ✗ | ✗ | ✓ | ✓ (any org) | ✓ | `plan`; read by `reads_open_traces` |
| `set_tenant_template` (`platform.template`) | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | its own, never `limits`, `reads`, `require_mfa`, `require_sso`, models, `train_log`, `advice_traces` or `open_traces: true`; its `clear` keeps the operator's part | ✓ (any platform, models too; never the three sign-in and read settings) | ✗ | ✓ | `tenants::plan_template`; `directory_change` |
| `member.attrs` | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | ✗ | a member of its own tenant, from the user's headers | ✗ | ✗ | ✓ | `tenants::enroll` |

## 3. Trust boundaries and assumptions

### Write access to the catalog is root

Anyone who can write `memory_system` is fully trusted. Nothing in the engine defends against them, and
this document does not try to. They can:
- append any directory event at version 1, which skips every check above, or one a server can't read (a
  higher version, an unknown op). That stops every server older than it: each signs no one in, refuses
  directory writes and reports not ready until it is upgraded, and says so (an `ALERT` line, the
  `memstore_directory_blocked` metric, the `directory_blocked` alert, `/ready`, `identity check`). It
  denies service; it never serves a directory the change may have narrowed.
- write a snapshot whose state doesn't match the log. A first load doesn't use it: without a seal this
  server's key opens, the snapshot is checked against the log and the log is replayed. A mismatch is an
  `ALERT` line and `memstore_directory_snapshot_refused_total`.
- rewrite the audit and key-usage tables, and memory.

So `memory_system` must be writable only by the servers and the operator. Read access to the bucket
exposes the directory: members, domains, key hashes and sealed secrets. That is why secrets are sealed
or referenced, and why key hashes are sha256 of keys with at least 32 random characters.

### What `AMPUP_MEMORY_SECRET_KEY` protects

| It protects | It does not protect |
|---|---|
| Org IdP client secrets stored as `sealed:…`, against anyone who reads the bucket. They are sealed with AES-256-GCM, with the org name as AAD, so a sealed value pasted into another org won't open. (`secret.rs:SecretKey::seal`, `open`) | The same secrets against anonymous callers: `protected_resource` hands out a public client's resolved secret, and an undeclared one's (which `identity check` flags). A confidential client's secret is never taken. |
| Directory snapshots. A server holding the key seals each snapshot it writes (AES-256-GCM over its format, extent, digest and a hash of its state), and a first load starts from a snapshot without reading the log before it only if the seal opens here. (`Snapshot::sealed_with`, `Snapshot::sealed`) | `env:` secrets, which live in the server's environment |
| | The integrity of the log. Nothing in it is signed. |
| | Key hashes, key usage, the audit |

It must be the same on every replica, and on every machine that runs `--direct auth setup` (the CLI seals
with its own environment, in `cli.rs:Target::change`). A replica with a different key, or none, can't
open the secret. `protected_resource` then leaves it out (it logs the error and returns no secret), and
signing in to that org through that replica fails. `SetProvider` with a sealed value is refused there.
There is no key rotation: to rotate, change the key everywhere, then run `auth setup` again for each org.
`ampup-memory identity check` (`directory_secrets_check`) reports secrets that don't open here.

### How far replicas lag

| What | Window | Where | On failure |
|---|---|---|---|
| Directory fold (memberships, `resolve`, `show`, `/me`, audit stamps) | 1 s (`AMPUP_MEMORY_MAX_STALENESS_MS`). A server's own writes are visible at once. | `Store::directory`, `directory_loaded_after` | Blocks on the catalog. An error fails the request closed. |
| Keys, providers (authentication) | 5 s (`PROVIDERS_TTL`) | `server/mod.rs:directory_auth` | Fails closed. `resolve` re-checks the key against the 1 s fold, so a revoked key usually loses its scope within about 1 s. |
| Auth0 bindings (`auth0_orgs`) | 5 s for `via.orgs`, re-checked against the 1 s fold by `vouched`: a token counts only where both agree | `directory_auth`; `Directory::vouched` | Fails closed: a rebinding takes effect within about 1 s, an unbinding at once on the server that made it |
| Auth0 operators | The token's life (Auth0's ID token expiry, 10 h by default): removing someone from the operators' Organization takes effect when their token expires. The disabled list (`/closure`) stops them at once. | `tokens.rs:Auth0::caller` | — |
| Callers through a gateway (Google, Snowflake, IAP groups) | 110 s (`CALLER_TTL`). Not cached for bearer tokens. A closure push invalidates it. | `request_principal` | — |
| Memory tables | 1 s, served stale in the background up to 6 times that, 60 s at least (`Store::hard_staleness`) | `Store::rows` | — |
| Org IdP JWKS | 1 h TTL, refetched at most once every 30 s on an unknown `kid`. A failed issuer is retried after 60 s. | `tokens.rs` (`JWKS_TTL`, `JWKS_MIN_REFETCH`, `ISSUER_RETRY`) | — |
| The keys file (`AMPUP_MEMORY_API_KEYS`) | Looked at every 2 s (`KEYS_FILE_POLL`) and read again when it changes. The new keys take effect whole, so a key taken out is refused within about 2 s, with no restart. | `TokenAuth::reload_keys_file`, `server::keys_file_watch` | A file that can't be read or doesn't parse keeps the keys last read; `memstore_keys_file_failing` is 1 and the log says `ALERT` until it reads again |
| Non-admin file keys | Judged against the directory at every look at the keys file (2 s). On a server with `AMPUP_MEMORY_DIRECTORY=required`, the writer imports those it can on that look, so a key whose user joins their one org is imported within about 2 s; other servers serve the import within their 5 s key cache. Whether a hash was ever a directory key is read from the log on the writer's looks that have a key to import, and at most once a minute elsewhere. | `server::keys_file_watch`, `file_keys::pass` | A failed import (or an unreadable log) is an `ALERT` line, said once per reason and tried again on the next look; where the directory is required, the key is refused meanwhile |
| Audit buffer | 60 s. Refusals hold half of it; the people one org's IdP signed in hold at most 100 rows of their own, the rest counted in one row under the IdP (`idp:<org>`), so its minted names can't push out anyone else's. | `audit::flush_interval`, `Recorder::refusal_via` | Retried. An org delete flushes the deleting server's buffer before its purge. Another server's buffer may still hold the deleted org's rows: its flush drops them (`audit::row_stays`, against the directory read at the flush), and after writing it reads the directory again and removes any rows of an org deleted meanwhile (`Store::unwrite_gone`), so a delete that raced the write leaves none of them stored. |
| Key usage | 1 h | `KEY_USE_FLUSH` | Retried every minute. A deleted org's key uses are dropped and removed again as the audit's are (`audit::key_use_stays`). |
| A blocked fold (a newer version, or an unknown op) | Until the server is upgraded | `Folded::apply` | Fails closed: signs no one in, refuses writes, `/ready` answers 503 with `directory_blocked`. |

### Read paths and what they trust

| Path | Reads | Trusts |
|---|---|---|
| Bearer to caller (`request_principal`) | The keys file, `directory_auth` (5 s), and OIDC or JWT signatures, from the headers alone: `handle` runs it before reading the body, and refuses a caller it doesn't know with the body unread (BigQuery's service agent, which names its caller in the body, has its body read once its token is shown to be the agent's) | The catalog for keys and providers; the IdPs for identity, bound to their org; the app JWT issuer and gateways completely |
| Scope selection (`select_scope` → `Directory::resolve`) | The 1 s fold | The catalog. A caller with no selection and no directory route gets the served scope. |
| Memory reads (`/search`, `/query`, `/episode`, MCP) | The scope, then episode ACLs (`acl.rs`), then `may_read` | The catalog grants on namespaces. Facts are visible only if every cited episode is. |
| A person's own sessions, turn by turn (`/turns/search`, `/turns/read`, `/turns/resume`, `search_sessions`, `resume_session`; `server::turns::reader`) | One index: that of the caller's own sign-in, in the scope selected. Each hit's part, then, must be one its author reads now. Following a chain of sessions carried from agent to agent (`resume_session`) reads what the caller's own parts say of themselves (ids kept in the part), and follows only sessions whose parts the caller signed. A session's page (`/admin` `conversation` with `chain` or `member`) follows its author's chain the same way, over that author's parts alone, for the readers its full transcript has. | The sign-in alone; nothing in the request names whose they are. A caller with none of their own here (every key but a person's own and a platform key naming a member, a recorder acting for one, a viewer, a branch or a past time), and anyone asking about another's, gets the answer an unknown session gets |
| Appending to and forgetting from a person's own sessions (`POST /turns`, `/turns/forget`; `turns_append`) | The caller's own rows of that session, by the author each row's source names. Forgetting all of it takes the server's sessions of that conversation too (`sessions`; by its app and id, and their asker), with their log rows and the hook's note | The sign-in alone, and a person's only (`own_acl`): every key is refused, a personal one too. `commit_checked` reads the directory again once its rows are written, so someone disabled or taken out of the org meanwhile commits nothing |
| `/me`, `show`, `orgs`, `standing` | The fold, plus `key_usage` for `show` (with `fields`, only when `keys` is asked); the fold alone for `orgs`, `standing` and `show` with `fields` (on the server asked, never an org's cell; with `"fresh": true`, the directory as the catalog holds it now, so a read that follows a change made on the org's cell sees it; with `"directory_at"`, the position an `/admin` answer carried, the fold held when it has reached that position, else the catalog read now, so the change that answer was for shows on any server without a catalog read on every call) | The catalog. `/me` is reduced for ingest keys, and refused to directory keys. |
| Audit (`audit::collect`) | The audit table, the fold (the incarnation, `Org::created_at`), the log's changes since that incarnation, and this server's buffer | The catalog, and the incarnation stamps |
| `protected_resource` (anonymous) | The fold; it resolves the secret of a client that isn't confidential. The `resource` it names, and every 401's `WWW-Authenticate`, come from `AMPUP_MEMORY_PUBLIC_URL` (`public_url`, at start) | Nothing about the caller, its `Host` header included |
| A server's first load | The newest snapshot plus the log after it, if this server's key sealed it; else the whole log, with the snapshot checked against it | The log; a snapshot only under its seal |
| `check_directory`, `identity check` | A replay of the whole log, compared with the snapshot | The log |

### A forget and the writes under way

A person's forget and a save in their name can run on two servers. The save is refused if it began before the forget,
though they are invited again before it lands; one begun once they are back is saved.

- **Order of a forget:** the `member.remove` with the detail `forget`; the mark, a row in `memory_system.ledger` under
  the scope `forgets_<org>` holding that event's `at`, and no person; what they wrote, read and deleted; the
  `member.forget`. It can be run again from any point.
- **Order of a write:** where the directory's log stood when it began (`Begun`), for a request in the directory that let
  it into its scope; carried through the group commit, its tries and the tasks it starts; its rows; then, at each try of its ledger row, the
  org's newest mark in the snapshot the row goes on. With a mark newer than the directory held, the directory is read
  first, once for all that wait. It is refused if it began before the forget of a person it names was over, and so is
  one that doesn't say when it began. A forget is over with its `member.forget`.
- **Who is let in, and when:** nobody is added again before their forget is over (`Org::forgetting`). `plan` refuses
  `AddMember`, `AddToTeam` and `Invite` of them: 409, `code: forget_unfinished`, with when it began. `Sync` leaves that
  person out, applies the rest and names them in `left_out`; the next import adds them. One that stopped is run again,
  on any server, and is over once that run ends.
- **Two forgets of one person** delete the same, and the first to end ends both. The other stops where it next looks,
  before each scope and in the commit of its `member.forget`, and answers 200, saying that another run finished it.
  Neither stops the other sooner, so a request sent again and again never keeps the first from its end. A server from
  before this doesn't look, and adds people while their forget is at work.
- **An org deleted, or made again, during a forget:** the forget stops in the same places: 409, `code: org_gone`.
- **A save to an org or a team that is deleted:** the tables a write needs are made only once the directory, read just
  before and again just after, says the org or team isn't deleted (`offboard::Making`). If it is, the save is refused:
  403, and not to be sent again, as one of the same name made since is another's. 503 where the directory can't be read.
  A name the directory doesn't know is let through.
- **Why no order slips through:** the ledger takes a row only on the snapshot it was checked against. A mark that lands
  between the two moves the ledger, and the write is checked again. A write that lands before the mark is in the ledger
  as the forget starts to read.
- **What a write names of a person:** whoever makes it, the askers of the log rows, the author of its records, the one
  reader of a record a platform sent, and the authors of the records its facts cite. A cited record that is gone counts
  as theirs. Those whose sessions a lesson is learned from, or whose notes and facts are shared with their team, are said
  beside the commit (`Store::commit_drawn_from`) and written nowhere. The sources of a compiled skill count as
  cited, and one of them gone refuses it whoever took it away (`Store::commit_compiled`), as do
  the records a grown schema was drafted from (`Store::set_schema_drawn_from`).
- **A server that has read neither the forget nor the new invitation** (`Store::directory_lag`) lets the person in by
  the older directory, so a save sent after both may be refused there once. Sent again, it lands.
- **A directory that can't be read:** the write fails, to be sent again. It is never let through unchecked. Writes to
  orgs without a newer mark go on.
- **A refused write** takes back its rows and texts before its sender is answered. A server stopped before that leaves
  them, as any save it stops in the middle of does; no reader sees them.
- **The place in the log** never goes back and is never given twice: each change's `at` is later than the last one's, by
  the compare-and-set it lands on. A snapshot keeps the `at` it was folded to. The one rewrite of the log drops
  `org.settings` rows of deleted orgs, whose later `org.delete` stays.
- **The mark is no scope's commit.** It moves no heads. An org's clear, a team's purge and every compaction keep it; the
  org's delete takes it.

## 4. Deploy and upgrade rules

| Rule | Why | Enforced by |
|---|---|---|
| **Upgrade readers before writers.** A release that writes a new event version reaches every server, and every `--direct` CLI, before any of them writes it. | An old reader stops at the first newer row (fails closed): it signs no one in and reports not ready until it is upgraded. It never misreads it. | `Folded::apply`, `sync_closures`, `/ready`, the `memstore_directory_blocked` metric |
| Bump `EVENT_VERSION` when an event gains a field or meaning an old fold would ignore. Write a new op at `OPS_VERSION` (4) or later. | An unknown op stops the fold at any version, but engines before that rule read up to version 3 and skipped unknown ops. Unknown fields at a known version are still skipped. | `readable`, `Folded::apply`; review for fields |
| Bump `SNAPSHOT_FORMAT` whenever `apply_events`, `SnapOrg` or `SnapKey` change | An old snapshot would load as the wrong state | `.github/scripts/repo-rules.py` (`SNAPSHOT_PIN`): Lint fails on a change to them until the format is bumped, or the pin is moved on purpose. A mismatched format means the log is replayed. |
| A new plan rule that depends on new fold state can't be protected by the version gate alone. Old binaries keep planning without it. Ship it with a version bump on the event the old planners would mis-handle, and refuse the old planners' result in the fold where you can. `purging` is done this way: `org.delete` is at version 2, and an `org.create` while purging isn't folded. | The gate stops old *folds*, not old *planners* | `PURGE_VERSION`; `apply_events` (`org.create`) |
| Wire: `create_key` sends the key itself, `{"key": "msk_…"}`, and the server hashes it. A request with `sha256` is refused. **Upgrade servers before CLIs.** A CLI from before this change can't create keys against a server from after it, and the reverse fails too (the change doesn't parse). | A client-named hash allowed key takeover | `Change::CreateKey`, `directory_change` |
| Wire and fold: the `ingest` role. A server from before it can't parse a `KeyDetail` with `role: ingest`. It skips the `key.create`, so the key is unknown there, which fails closed. That is serde's doing, not the version gate's. **Upgrade servers before creating ingest keys.** | — | `apply_events` (`.ok()` on the detail) |
| Wire and fold: the `directory` role. As with `ingest`, an older server can't parse a `KeyDetail` with `role: directory`, skips the `key.create`, and so refuses the key (fails closed). **Upgrade servers before creating directory keys.** A snapshot an older server takes leaves the key out; a newer server that loads it doesn't know the key until it is made again. | — | `apply_events` (`.ok()` on the detail) |
| Fold: an ingest key's source prefixes (`key.create` with `sources`, `key.sources`) are written at version 2, every other change at 1. A server before them stops folding at the first such change (fails closed) instead of reading the key as free to write any source. **Upgrade servers before setting a key's sources.** | An old fold would drop the prefixes | `SOURCES_VERSION`, `Folded::apply` |
| `AMPUP_MEMORY_SECRET_KEY` is the same on every replica and on every `--direct` machine | See §3 | `identity check` (per replica) |
| `AMPUP_MEMORY_PUBLIC_URL` is set on every server with token auth that listens beyond loopback | Sign-in discovery names it; without it the only other source would be the request's `Host`, which the caller sets | `public_url` (`serve` refuses to start) |
| `AMPUP_MEMORY_API_KEYS` is the same on every replica | Each server serves its own file's keys, and an import through it takes its rows from that file. A key one file lacks works only where a file has it; a bearer a directory key holds is that key everywhere | Nothing; each server reads its file again when it changes |
| A non-admin file key is for a server that serves its own scope (a single self-hosted server, an `AMPUP_MEMORY_TEAM_CSV` team): there it reads that scope, never an org's. A server with `AMPUP_MEMORY_DIRECTORY=required` takes none: it imports those it can (§1), and `ampup-memory identity check` and the server's `ALERT` lines (and `memstore_file_keys{id, user, state}`) name the rest, with what to do (`ampup-memory apikey import --org <org> [--team <team>] --from <file> --only <id>`, or a new key from `ampup-memory apikey create`). Admin keys stay in the file. | One key system for orgs: a bearer is one caller everywhere, revocable in the directory with no restart | `file_keys::pass`; `identity check` |
| Upgrade every server before relying on a forget to refuse what is under way (`SNAPSHOT_FORMAT` 24, `crate::forgets`). An older server neither leaves marks nor looks for them, so this holds once every server runs this release. An older server keeps the marks in every rewrite of the ledger: it takes no row whose scope it doesn't know. Deleting an org on one leaves its marks, which name an org and no person. | A save under way as a person is forgotten may need the forget run again | Run the forget again once every server is upgraded |
| Upgrade every server before importing keys (by the server or `apikey import`) once the fleet runs the release that bound file keys to no org (`SNAPSHOT_FORMAT` 11). An older server reads a new import (no `verified` mark) as a directory key that isn't the file key's own, and refuses the bearer where its keys file holds it: it fails closed. A request selecting an org with a non-admin file key, or an org change made with one, is refused from this release on, on every server: move each such key into the directory first. | No key reads more on a mixed fleet; a key may be refused on an old server until it is upgraded | `identity check` (`warn file key`) |
| **Upgrade every server before adding a platform row to the keys file.** A server from before tenants doesn't know `platform`. A row without `user` doesn't parse there: the keys file is refused (on a reload its previous keys stay), so the platform reaches nothing. A row **with** a `user` parses as a plain non-admin file key in that user's name that ignores the tenant headers: bound to no org, it reads and writes that server's own served scope. Only an older server that runs with `AMPUP_MEMORY_DIRECTORY=required` (`MEMSTORE_DIRECTORY=required`, as releases from before the rename call it) refuses such a key, and even it imports one whose user is a member of exactly one org, as that member's key there. So write platform rows without `user`. The tenant events are at `TENANTS_VERSION` (7), so an older server stops its fold at the first one (fails closed) instead of folding a tenant's org without its platform. **Before rolling back** to a release from before tenants, take the platform rows out of the keys file, or the older server refuses the whole file (giving a row a `user` instead makes it a file key over the served scope, as above, unless the directory is required); and never roll back once a tenant exists, since the older fold stops at the tenant events. | A mixed fleet must never serve a platform key as anything but a platform, or as a key over a served scope | `parse_keys`, `Folded::apply` |
| Never roll back past the release that added the event version gate | Binaries before the version gate fold any row. Binaries before `retired_keys` and `purging` don't know them. | — |
| New columns are added in place, and old rows read them as null (`org_created_at`, `version`) | Mixed fleets keep writing | `audit::collect` falls back to time for rows with no incarnation |

## 5. Threat model for future changes (paste into agent and PR prompts)

> Before writing code that changes the directory, a key, a role, an identity source or a read path,
> answer each of these in the PR description. Use `docs/design/directory.md`.
>
> 1. **Which callers** (from the matrix in `docs/design/directory.md` §2) can now do something they couldn't
>    before? Which can no longer? Fill in the new row or column of the matrix.
> 2. **Where is the check**, and does it run inside the CAS (`plan`, or a closure passed to
>    `append_directory_with`)? A check made outside it is a TOCTOU.
> 3. **Identity.** Can one bearer, hash, email or client now name two callers, in two orgs, on two
>    replicas, or before and after a revoke? Can a caller choose a value (a hash, an issuer, an env name,
>    an id) that someone else holds?
> 4. **The org IdP.** An org's own IdP controls the email claim. Does the change let it reach anything
>    outside its org, or rights tied to a bare user id (closures, the disabled list, file keys)?
> 5. **Keys.** Does any key role, file key or ingest key gain a read, a write or a management op? Does
>    revoking still stop it within the TTL, on every replica, including its file twin?
> 6. **The fold.** Is there a new op, field or meaning? Then: what does a server one release older do
>    with the row? If it would widen access or misread the row, bump `EVENT_VERSION`. If `apply_events`
>    changes, bump `SNAPSHOT_FORMAT`. If old *planners* must stop, say how.
> 7. **Lifecycle.** What happens to the new state on `org.delete`, `team.delete`, `member.remove`,
>    `key.revoke`, and when the name is re-created? Is it purged, retired or incarnation-stamped?
> 8. **Lag.** What does a replica that is 1 s, 5 s or 60 s behind do with it? What does a replica on the
>    previous release do?
> 9. **Secrets.** Does anything new reach the log, the audit, `/metrics`, errors or views? Does anything
>    new depend on `AMPUP_MEMORY_SECRET_KEY` or the keys file being the same everywhere?
> 10. **Wire.** Do older CLIs or newer servers break, or silently mean something else? State the deploy
>     order.
> 11. **Tests.** Which flow in `crates/memstore/tests/` covers it? What is the refused-caller step? Show that it fails
>     without the fix.

## 6. Simplification candidates (not implemented)

| Candidate | Removes | Cost | Benefit |
|---|---|---|---|
| Model the caller as one enum (`Operator`, `Person{via}`, `OrgKey`, `FileKey`) instead of `superuser`, `owner`, `via.key`, `via.orgs` and `via.person`, and make `plan` the only gate | Gates split across `directory_change`, `offboard::may_manage` and `plan` | Medium refactor; the tests stay as they are | §2 becomes one `match`. A new op can't forget a caller kind. |
| One cache for authentication: index the 1 s fold by sha256, and drop `directory_auth`'s separate 5 s cache | `PROVIDERS_TTL`, `DirectoryAuth` | Small to medium. Authentication then reads the catalog once a second, as `resolve` already does. | Revocation latency becomes one number, 1 s |
| Fold `purging` and `purged` into one `OrgState` per name, kept with the deleted incarnation | Two sets plus `created_at` handling | Small, plus `SNAPSHOT_FORMAT` 4 | The lifecycle in §1 becomes a real state machine |
| Derive `key_usage` from the audit's hourly `Key` rows | The `key_usage` table, its flusher, its purge | Small to medium. `apikey list` reads the audit instead. | One table fewer to purge on org delete |
