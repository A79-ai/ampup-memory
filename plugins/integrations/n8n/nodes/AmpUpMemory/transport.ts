import type { IDataObject, IExecuteFunctions, IHttpRequestMethods, JsonObject } from 'n8n-workflow';
import { NodeApiError } from 'n8n-workflow';

export const CREDENTIAL = 'ampUpMemoryApi';

// One request to the AmpUp Memory server named in the credential. A refusal comes back as the server's own reason
// (a 503 for advice on a server with no model says so), not as a bare status.
export async function call(
	ctx: IExecuteFunctions,
	itemIndex: number,
	method: IHttpRequestMethods,
	path: string,
	body?: IDataObject,
): Promise<IDataObject> {
	const credentials = await ctx.getCredentials(CREDENTIAL, itemIndex);
	const baseURL = String(credentials.url ?? '').replace(/\/+$/, '');
	const response = (await ctx.helpers.httpRequestWithAuthentication.call(ctx, CREDENTIAL, {
		method,
		baseURL,
		url: path,
		body,
		json: true,
		returnFullResponse: true,
		ignoreHttpStatusErrors: true,
	})) as { statusCode: number; body: unknown; headers?: IDataObject };
	const data = (response.body ?? {}) as IDataObject;
	if (response.statusCode >= 400) {
		const reason =
			typeof data === 'object' && data !== null && 'error' in data
				? String(data.error)
				: typeof response.body === 'string'
					? response.body
					: `HTTP ${response.statusCode}`;
		throw new NodeApiError(ctx.getNode(), data as JsonObject, {
			itemIndex,
			httpCode: String(response.statusCode),
			message: reason,
			description: describe(response.statusCode, path),
		});
	}
	return data;
}

// The read routes' row protocol: one row in, that row's value out.
export async function row(
	ctx: IExecuteFunctions,
	itemIndex: number,
	path: string,
	...args: unknown[]
): Promise<unknown> {
	const answer = await call(ctx, itemIndex, 'POST', path, { data: [[0, ...args]] } as IDataObject);
	const value = ((answer.data as unknown[][] | undefined)?.[0] ?? [])[1];
	if (value && typeof value === 'object' && !Array.isArray(value) && 'error' in value) {
		throw new NodeApiError(ctx.getNode(), value as JsonObject, {
			itemIndex,
			message: String((value as IDataObject).error),
		});
	}
	return value;
}

function describe(status: number, path: string): string | undefined {
	if (status === 401) return 'The server wants a key: set the API key in the credential.';
	if (status === 403)
		return 'The key may not do this here (check the org and team in the credential).';
	if (status === 503 && path === '/advice')
		return 'Advice is routed by a model, and this server has none: set one up on the server (ampup-memory service save-model).';
	if (status === 429) return 'Past the rate limit: try again in a moment.';
	return undefined;
}
