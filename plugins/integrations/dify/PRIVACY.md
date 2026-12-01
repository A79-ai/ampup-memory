## Privacy

This plugin sends what a workflow gives it (a note to remember, a search query, a task to get advice on, a
session's outcome and transcript) to the AmpUp Memory server named in its credentials, and returns that server's
answer. It sends nothing anywhere else and keeps nothing itself.

- **Credentials**: the server URL, and an API key, org and team when set. Dify stores them encrypted; the plugin
  sends the key only to that server, as a bearer token.
- **Where the data goes**: to the server you name. A server on your own machine or your own personal server keeps
  everything with you. The hosted service (https://memory-api.ampup.ai) keeps it under AmpUp's privacy policy:
  https://www.ampup.ai/privacy-policy.
- **Retention and deletion**: notes stay in the memory until their author forgets them (`POST /forget`) or an admin
  deletes them; see the server's documentation.
