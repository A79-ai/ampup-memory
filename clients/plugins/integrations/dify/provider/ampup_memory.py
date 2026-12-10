from typing import Any

from dify_plugin import ToolProvider
from dify_plugin.errors.tool import ToolProviderCredentialValidationError

from ampup_client import AmpUpMemoryError, call


class AmpUpMemoryProvider(ToolProvider):
    def _validate_credentials(self, credentials: dict[str, Any]) -> None:
        # Who the key is: 200 for a key the server takes, and on a server with no sign-in.
        try:
            call(credentials, "GET", "/me")
        except AmpUpMemoryError as e:
            raise ToolProviderCredentialValidationError(str(e)) from e
