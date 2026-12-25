# Running people on your own engine

For an engine you run in your own cloud, behind your own load balancer, whose people sign in with your identity
provider (Okta, Entra ID, Cognito or any OpenID Connect provider). Everything here is the `ampup-memory` CLI against
your engine's address, from a machine in your network. There is no admin console, and nothing about your people
leaves your engine: the org, its teams, members and keys live in the engine's own store.

The examples use `https://memory.internal.example.com` for the engine and `acme` for the org.

## 1. Before you start

- The engine's admin key: the operator key made at install (`ampup-memory keys new <keys file> --user svc:operator
  --admin`, in the file `AMPUP_MEMORY_API_KEYS` names). Keep it where your secrets live; it is the only key that can
  disable a user.
- In your identity provider, an app for AmpUp Memory: a public (native) client with PKCE and the redirect URI
  `http://127.0.0.1:<port>/callback` (any port where the provider allows it, else register one and set
  `AMPUP_MEMORY_LOGIN_PORT` for your people). Its ID token should carry `email`, `email_verified` and a groups claim.
  Okta adds groups when the app's groups claim filter is set; Entra ID when "groups" is added to the ID token's
  optional claims; Cognito puts them in `cognito:groups` (`--groups-claim cognito:groups` below).
  Keycloak: the issuer is `https://<host>/realms/<realm>`; the redirect URI `http://127.0.0.1/*` takes any port; a
  "Group membership" mapper with "Full group path" off adds `groups`; and sign-in asks for `offline_access`, so keep
  it among the client's optional client scopes and keep the `offline_access` role in the realm's default roles.
- No outbound internet is needed. Install `ampup-memory-client` from your own copy of the release
  (`AMPUP_MEMORY_INSTALL_FROM`, see `clients/plugins/ampup-memory/bin/install.sh`) and set `AMPUP_MEMORY_CLIENT_UPDATE=off`
  so it never looks for updates (without it, a sign-in waits up to 2 s for GitHub before going on).
- Where to run the commands below: `ampup-memory` is released for macOS and Linux; from Windows, run it in WSL.
  The people who only sign in and use memory need `ampup-memory-client` alone, which runs on Windows too.

## 2. Set up the org (once)

```bash
E=https://memory.internal.example.com
ampup-memory auth login --server $E --api-key "$OPERATOR_KEY"     # sign in as the engine's operator
ampup-memory create-org acme --admin it-admin@example.com          # the org, and its first admin
ampup-memory auth setup --org acme --provider okta \
  --issuer https://example.okta.com --client-id 0oa1example --public-client
ampup-memory auth setup --org acme --test                          # sign in through it once, see what it says
```

`--provider entra --tenant <directory id>` and `--provider oidc --issuer <url>` (Cognito:
`https://cognito-idp.<region>.amazonaws.com/<pool id>`) work the same way. Add `--require` to make the provider the
only sign-in that counts in the org.

### An identity provider inside your network

The engine reads an org's provider only from public https addresses, so that no org admin can point it at your
network. A provider only your network reaches (Keycloak, ADFS or the like on a private address) is refused until the
engine's operator lists its host in the engine's environment:

```bash
AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS=acme=idp.internal.example.com   # comma-separated, [org=]host[:port] (443 if no port)
AMPUP_MEMORY_PRIVATE_ISSUER_CA=/etc/ampup-memory/internal-ca.pem   # if its certificate is from your own CA
```

Restart the engine, then run `auth setup --provider oidc --issuer https://idp.internal.example.com/...` as above.

- A listed host may resolve to a private address (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, fc00::/7). It is still
  read over https only, from the address that was checked. Link-local addresses, the cloud's metadata service,
  loopback and shared (100.64.0.0/10) addresses stay refused even for a listed host.
- A listed host opens that one port (443 unless the entry names one, as in `idp.internal.example.com:8443`), not
  the host's other services.
- List the provider's own host, and the host of its signing keys if that's a different one. A provider whose
  document or redirect names another private host is refused.
- The CA is trusted for listed hosts only, and the engine won't start if the CA file has no certificate or an
  entry isn't a host or host:port.
- Name the org an entry is for (`acme=idp.internal.example.com`): then that host is that org's alone, and another
  org's `auth setup` naming it (as its provider, its signing keys or a redirect) is refused like any provider the
  engine can't read. List a host once per org that shares it (`acme=idp...,globex=idp...`). An entry without an org
  (`idp.internal.example.com`) is for every org on the engine: fine for an engine that serves one org.
- An entry names a host, not an address: list the name your org's provider is reached by, as its issuer and its
  keys' URL write it.
- Narrowing an entry takes effect at the restart: an org's provider set up while the host was listed for it signs
  no one in afterwards. The entry names the org, so an org deleted and created again under the same name keeps it.
- The list is the engine's, not an org's. `auth setup` can't add to it.
- People sign in from their own machines, which reach the provider too. The plugin trusts the operating system's
  certificates (the macOS keychain, the Windows certificate store, the Linux system bundle) as well as public ones,
  so a CA your IT has installed on their machines is enough. The engine is stricter: for an org's provider it trusts
  public CAs and `AMPUP_MEMORY_PRIVATE_ISSUER_CA` only, never what its own machine's store holds.

## 3. Teams, groups and domains

```bash
ampup-memory team create engineering --org acme
ampup-memory team create sales --org acme
ampup-memory auth map-group eng-all --team engineering --org acme   # people in the IdP group join the team
ampup-memory auth domain add example.com --team engineering --org acme   # verified emails there join the org
ampup-memory team list --org acme
ampup-memory team admin engineering ana@example.com --org acme   # ana edits the team's context and sees its people's usage totals; --remove takes it away
```

With groups mapped, adding someone to the group in your identity provider puts them in the team at their next
sign-in, and taking them out of it takes them out. `auth unmap-group` and `auth domain remove` undo these.

## 4. One person at a time

```bash
ampup-memory member add pat@example.com --org acme                  # a member; --role admin for an admin
ampup-memory member list --org acme
ampup-memory member remove pat@example.com --org acme
```

An org admin can do sections 3 and 4 signed in as themselves: `ampup-memory join $E` signs them in through the org's
identity provider.

## 5. Lock someone out now

```bash
ampup-memory users disable pat@example.com        # the operator's sign-in, or --key / AMPUP_MEMORY_ADMIN_KEY
ampup-memory users enable pat@example.com
```

Every request as that person is refused from their next request, on every replica, even with a token their identity
provider issued before. Disabling is the operator's: the admin key, not an org admin's sign-in. Do it in your identity
provider too, so they can't sign in again.

## 6. Your people sign in

In Claude Code, with the AmpUp Memory plugin installed: `/ampup-memory:login https://memory.internal.example.com`.
In a terminal: `ampup-memory-client join https://memory.internal.example.com`. The engine names the org's identity
provider, the browser opens there, and the sign-in is kept on that machine for the plugin's MCP server and hooks,
renewed with the provider's refresh token. To set it for everyone, put `AMPUP_MEMORY_URL` (and `AMPUP_MEMORY_ORG`)
in Claude Code's managed settings.

Someone the provider signs in who is in no mapped group, no added domain and not added by hand is told they aren't
a member of the org, and an admin lets them in as in sections 3 and 4.
