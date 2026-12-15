Sign this machine in to the team memory (AmpUp Memory). Run this in the terminal, adding the words after this command
as they are (a server such as `https://memory.example.com`, `--org <org>`, `--create-org`):

```bash
"$HOME/.local/bin/ampup-memory-client" join https://memory-api.ampup.ai
```

When the words name a server, put it in place of `https://memory-api.ampup.ai`. The browser opens to sign in. Report
what it printed in a line or two: who signed in and in which org, and that the memory is on from the next chat. If it
says the person is in no org yet or in several, say that `/ampup-memory-login --org <org>` names one (in none yet, that
asks to join it, and its admins are emailed to approve), and that `/ampup-memory-login --create-org` makes their own
where it offers to. If the client isn't installed yet, say that a new chat installs it, and to run this again then.
