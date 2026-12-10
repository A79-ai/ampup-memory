# Sign-in to a self-hosted engine

Checks that a person's client signs in to a self-hosted engine by its address alone, with the org's own identity
provider and no hosted console. A real engine and a mock OIDC provider run on this machine. The org is set up as
[the admin guide](../../../docs/guide/customer-hosted-admin.md) has the operator do it: a mapped group, a verified email
domain and an admin. Then each person signs in with `ampup-memory-client join <engine> --no-browser`.

```bash
tools/dev/byoc-signin/check.sh                                   # the client on this machine, about 1 minute
GCP_PROJECT=<project> tools/dev/byoc-signin/windows-vm.sh        # the client on a throwaway Windows VM, about 15 minutes
```

What it checks, each printed as `pass` or `FAIL`; the exit code is 0 only when all pass:

- The engine names its org in its sign-in metadata, with no `?org=` in the address.
- Members get in: one through a mapped group, one through a verified email domain, and the org admin.
- A person in neither is refused, with the message telling an admin how to let them in.
- The sign-in is kept under `<engine>#<org>`, and only its owner can read the file (mode 600, or the Windows ACL).
- The plugin's MCP bridge (`ampup-memory-client mcp`) serves members and refuses the outsider's call.
- A sign-in that is about to end refreshes on the next call.
- `ampup-memory users disable` cuts a member off at once, while their token is still valid, and `users enable`
  lets them back in.
- The provider's host is listed for acme alone (`AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS=acme=...`): a second org's
  `auth setup` naming it is refused, and the engine's log says why.

`client.sh` is the client's half: `check.sh` runs it here, or pipes it over ssh to another machine (`--ssh`), carrying
the engine's and the provider's ports there with `ssh -R`. `windows-vm.sh` builds the client for Windows with mingw,
starts a Windows Server VM on GCP, and calls `check.sh --ssh` against it. The VM is deleted when the script ends, and
GCP deletes it after 3 hours whatever happens. Its header lists what it needs.

Not covered: a real identity provider (Okta, Entra ID, Cognito), a browser sign-in, and the update check before
sign-in (the harness turns it off).
