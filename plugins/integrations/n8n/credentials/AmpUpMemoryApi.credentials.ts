import type {
	IAuthenticate,
	ICredentialDataDecryptedObject,
	ICredentialTestRequest,
	ICredentialType,
	IHttpRequestOptions,
	INodeProperties,
	Icon,
} from 'n8n-workflow';

// Any AmpUp Memory server: one on this machine (`ampup-memory serve --local`, no key), a personal server reached
// with a key, or the hosted service with an API key. The key, org and team are sent only when they are set.
export class AmpUpMemoryApi implements ICredentialType {
	name = 'ampUpMemoryApi';

	displayName = 'AmpUp Memory API';

	icon: Icon = { light: 'file:ampupMemory.svg', dark: 'file:ampupMemory.dark.svg' };

	documentationUrl =
		'https://github.com/A79-ai/ampup-memory/tree/main/plugins/integrations/n8n#credentials';

	properties: INodeProperties[] = [
		{
			displayName: 'Server URL',
			name: 'url',
			type: 'string',
			default: 'http://127.0.0.1:8080',
			placeholder: 'https://memory-api.ampup.ai',
			description:
				'The AmpUp Memory server: http://127.0.0.1:8080 for one on this machine, your personal server, or https://memory-api.ampup.ai',
			required: true,
		},
		{
			displayName: 'API Key',
			name: 'apiKey',
			type: 'string',
			typeOptions: { password: true },
			default: '',
			description:
				'An API key (msk_…). Leave it empty for a server on this machine, which takes no credentials.',
		},
		{
			displayName: 'Org',
			name: 'org',
			type: 'string',
			default: '',
			description: 'The org whose memory to use, when the key reaches more than one',
		},
		{
			displayName: 'Team',
			name: 'team',
			type: 'string',
			default: '',
			description: "A team within the org, to use the team's memory",
		},
	];

	authenticate: IAuthenticate = async (
		credentials: ICredentialDataDecryptedObject,
		requestOptions: IHttpRequestOptions,
	): Promise<IHttpRequestOptions> => {
		const headers: Record<string, string> = {};
		const apiKey = String(credentials.apiKey ?? '').trim();
		const org = String(credentials.org ?? '').trim();
		const team = String(credentials.team ?? '').trim();
		if (apiKey) headers.Authorization = `Bearer ${apiKey}`;
		// The wire names keep the engine's original prefix.
		if (org) headers['x-memstore-org'] = org;
		if (team) headers['x-memstore-team'] = team;
		requestOptions.headers = { ...(requestOptions.headers ?? {}), ...headers };
		return requestOptions;
	};

	// Who the key is: answers 200 for a key the server takes, and on a server with no sign-in.
	test: ICredentialTestRequest = {
		request: {
			baseURL: '={{$credentials.url.replace(/\\/+$/, "")}}',
			url: '/me',
			method: 'GET',
		},
	};
}
