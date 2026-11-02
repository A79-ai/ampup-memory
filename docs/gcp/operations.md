# Operations: upgrades, rollback, policy, audit

You decide when the engine changes. The vendor publishes releases; your policy says which channel you follow,
whether an upgrade waits for you, and when it may run. The agent in your project applies only what the control
plane signed, and only an image signed with the vendor's key you were given.

## Policy

| Setting | Values | Means |
|---|---|---|
| channel | `canary`, `early`, `ga` | which releases you're offered; `ga` is the default |
| update mode | `manual`, `auto` | `manual`: an upgrade waits in the console for you to approve; `auto`: it runs in the next window |
| windows | `DAYS@HH:MM+HOURS`, several allowed | when an automatic upgrade may start (UTC, for example `sat,sun@02:00+4`); none means any time |
| pinned | `on`, `off` | freeze the version; the console still shows what's available |
| actions | `on`, `off` | whether the vendor may ask the agent to run its allowlisted actions (restart, reindex, drain) |

## Upgrading

**GKE:** an upgrade replaces the engine's image at the next window (auto) or when you approve (manual). The agent reads
the new image's signature first; an image not signed with the vendor's key is refused and reported, whatever the
control plane says. The previous image stays in the registry for a rollback.

Rollback is the previous generation's image; the memory is unchanged (the engine reads an append-only ledger
and the index is rebuilt from it if the layout changed). After any change, `memstore preflight gcp --installed`
is the check.

## Audit

Two logs, both yours:

- **The engine's audit**, in your bucket, written by the engine and the agent: every upgrade, rollback, action,
  support session and command, and each admin change of a schema or an org. Read it as the operator with the
  admin key: `memstore audit --operator`, or `--kind support` for support alone.
- **Cloud Audit Logs** in your project record what the vendor's management identity did through GCP IAM:
  filter `protoPayload.authenticationInfo.principalEmail="<vendor management service account>"`.

## Monitoring

Cloud Monitoring has the service's request count, latency and instance count; alert on 5xx rate and on
`container/memory/utilizations` near 1. The engine's `/metrics` (Prometheus) is readable with the admin key
inside the project. The console shows what the agent last reported and marks a deployment stale after 10
minutes without a report.

## Secrets

The engine reads the model key from Secret Manager under the `memstore-` prefix. Rotate it by adding a new
version; the engine reads the latest at start and on the agent's `restart` action. The vendor's identity may
write `memstore-*` secrets (to roll a key it manages for you) and can't read any secret's value.

## Support

Read-only, time-boxed, written to your audit. What a support session may run, how to see one and how to end it:
[vendor-access.md](vendor-access.md).
