---
name: onprem-grant
description: Give an on-prem customer (or a named person) a read-only key to pull the AmpUp Memory on-prem image from our private registry, test the key, and hand it over safely. Use when asked to "grant <customer> access to the registry", "make a pull key / token for <customer>", "give <email> access to the on-prem image", or to rotate or revoke one.
---

# Grant a customer pull access to the on-prem image

The image is `us-docker.pkg.dev/devragapp/onprem/ampup-memory:<tag>`, private to GCP project `devragapp`.
`tools/deploy/onprem/access.sh` does the IAM work; this skill runs it, tests the result and hands it over.
Needs gcloud signed in as someone who can change devragapp's IAM.

## 1. Pick who it is for

| Recipient | Run | They get |
|---|---|---|
| A customer company, e.g. `teradata` (lowercase, starts with a letter, 2 to 25 letters, digits or dashes) | `access.sh grant <customer>` | Their own account `pull-<customer>@devragapp.iam.gserviceaccount.com` and a JSON key file. |
| A person or group with a Google account | `access.sh grant <email>` or `grant group:<email>` | Read access to the image and the tarball bucket with their own sign-in. No key file. |

Prefer one account per customer company over keys per person. Running `grant <customer>` again
rotates: it deletes the account's old keys and writes a new one, so tell the customer the old key stops working.

## 2. Grant

```bash
tools/deploy/onprem/access.sh grant <customer>
```

It prints the key file's path (in a fresh `mktemp -d` folder, never in the repo) and the commands the customer runs.
Never print, cat, copy into chat, commit or paste the key's contents anywhere. Refer to it only by path.

## 3. Test the key before handing it over

Use a throwaway Docker config so your own `docker login` is untouched. New keys can take ~20 s to work.

```bash
K=<key path>; D=$(mktemp -d)
base64 < "$K" | tr -d '\n' | DOCKER_CONFIG=$D docker login -u _json_key_base64 --password-stdin https://us-docker.pkg.dev
DOCKER_CONFIG=$D docker manifest inspect us-docker.pkg.dev/devragapp/onprem/ampup-memory:<tag> | grep architecture
DOCKER_CONFIG=$D docker manifest inspect us-docker.pkg.dev/devragapp/ampup/ampup-memory:latest   # must be denied
rm -rf "$D"
```

Pass: login succeeds, the on-prem tag shows `amd64` and `arm64` (`unknown` entries are the SBOMs), and the other
repository is denied. List the published tags with `gcloud artifacts docker tags list us-docker.pkg.dev/devragapp/onprem/ampup-memory`;
if the one they need is missing, run the `onprem-image.yml` workflow for it first.

## 4. Hand it over

Tell the user:
- the key's path, and that it goes to the customer's named contact through a one-time secret share, never email, chat or a shared doc;
- to delete the key folder after sending it (`rm -rf <folder>`);
- the customer's commands, as `grant` printed them:

```bash
base64 -w0 <customer>-pull.json | docker login -u _json_key_base64 --password-stdin https://us-docker.pkg.dev
docker pull us-docker.pkg.dev/devragapp/onprem/ampup-memory:<tag>
```

## Afterwards

- `access.sh list`: who has access and each customer key's age.
- `access.sh pulls <customer>`: what they pulled, from the registry's audit log.
- `access.sh revoke <customer>`: deletes the keys and disables the account. Images already pulled keep running.
- A VM that can't reach the registry: `access.sh link <tag> [amd64|arm64] [hours]` gives tarball download links, 12 hours at most.
