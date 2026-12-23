# On one VM, in a container

The on-prem image runs AmpUp Memory on a single VM: the server, its embedding model and the admin CLI in one
container, with everything it keeps in one folder. It needs no cloud account and no internet access; the only calls it
makes are to the model endpoint you give it. It is for one team sharing one memory. For separate memories per person,
teams or sign-in through your identity provider, run a server on a catalog ([self-hosting.md](self-hosting.md)).

The image is private: AmpUp gives each customer access to pull it, or a tarball to `docker load`. A release's tag never
changes, and there is no `latest`.

## Start it

```bash
sudo mkdir -p /srv/ampup-memory && sudo chown 65532:65532 /srv/ampup-memory   # the server's user in the container

docker run -d --name ampup-memory --restart unless-stopped \
  --network <your agents' network> --network-alias memory \
  -v /srv/ampup-memory:/data \
  -e AMPUP_MEMORY_LLM=openai -e AMPUP_MEMORY_LLM_URL=http://<gateway>:4000/v1 \
  -e AMPUP_MEMORY_LLM_MODEL=<model> -e AMPUP_MEMORY_LLM_KEY=<key> \
  us-docker.pkg.dev/devragapp/onprem/ampup-memory:<version>
```

- The model is any OpenAI-compatible chat endpoint, such as a LiteLLM gateway ([models.md](models.md)).
  `AMPUP_MEMORY_LLM=off` runs without one: it stores and searches, and learns nothing.
- With SELinux enforcing, add `:Z` to the volume.
- On an x86 CPU without AVX2 it searches by keyword only, and its log says so.

Agents reach it at `http://memory:8090/mcp` with `Authorization: Bearer <key>`. Port 8090 answers only callers with a
key. The server's own port, which needs none, listens inside the container alone.

## Run it from the CLI

The admin CLI is in the image, at the server's version:

```bash
alias memory='docker exec -it ampup-memory ampup-memory-client admin'

memory login --url http://127.0.0.1:8081 --key-file /data/admin.key   # once: kept in the data folder
memory settings set extract=true                                      # learn facts from what it is given
memory keys create --name my_agent --role writer                      # shown once
memory overview
memory import /data/inbox/runbook.md --wait                            # /srv/ampup-memory/inbox on the VM
memory advice
memory traces
```

[cli.md](cli.md#administering-a-local-server-ampup-memory-client-admin) lists every command. `docker exec` without `-t`
gives JSON, for scripts.

To read advice or sessions as a page, save it as one HTML file, which opens anywhere with no server. Leave out `-t`
here too, or the terminal changes the file:

```bash
docker exec ampup-memory ampup-memory-client admin advice list --html - > advice.html
docker exec ampup-memory ampup-memory-client admin traces show <id> --html - > session.html
```

## Back up, upgrade, go back

- **Back up:** `docker stop ampup-memory`, copy the folder, `docker start ampup-memory`. The copy holds the admin key and
  people's conversations.
- **Upgrade:** back up, `docker rm -f ampup-memory`, and run the start command with the new tag. The keys and the CLI's
  sign-in are in the folder, so they carry over. A server from before v0.2.50 has no admin key: its first start on
  v0.2.50 or later writes one, named `admin_2` where a key named `admin` exists already.
- **Go back** by restoring the backup. A directory log that v0.2.50 has written an admin key to makes an older server
  report not ready and refuse changes to keys and settings.
- **It won't start:** `docker logs ampup-memory` names the setting it can't read and what it expected, or the command
  that gives the folder to the right user.
