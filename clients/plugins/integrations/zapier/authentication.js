// Any AmpUp Memory server Zapier can reach: the hosted service with an API key, or a personal server at its public
// URL with a key. Zapier runs in the cloud, so a server only on your own machine (127.0.0.1) can't be reached.
// The URL less its trailing slashes; a loop, not `/\/+$/`, which rescans a long run of slashes once per slash.
const server = (bundle) => {
  const url = String(bundle.authData.server_url || '').trim();
  let end = url.length;
  while (end > 0 && url[end - 1] === '/') end--;
  return url.slice(0, end);
};

// Adds the key, org and team to every request to the server, each only when it is set.
const addHeaders = (request, z, bundle) => {
  const key = String(bundle.authData.api_key || '').trim();
  const org = String(bundle.authData.org || '').trim();
  const team = String(bundle.authData.team || '').trim();
  request.headers = request.headers || {};
  if (key) request.headers.Authorization = `Bearer ${key}`;
  // The wire names keep the engine's original prefix.
  if (org) request.headers['x-memstore-org'] = org;
  if (team) request.headers['x-memstore-team'] = team;
  return request;
};

// The server's own reason for a refusal (a 503 for advice on a server with no model says so).
const explainErrors = (response, z) => {
  if (response.status < 400) return response;
  let reason = response.content;
  try {
    reason = JSON.parse(response.content).error || reason;
  } catch (e) {
    // not JSON: the body as it is
  }
  const hints = {
    401: 'the server wants a key: check the API key',
    403: 'the key may not do this here: check the org and team',
    429: 'past the rate limit: try again in a moment',
  };
  const hint = hints[response.status] ? ` (${hints[response.status]})` : '';
  throw new z.errors.Error(`${reason}${hint}`, 'AmpUpMemoryError', response.status);
};

module.exports = {
  server,
  befores: [addHeaders],
  afters: [explainErrors],
  config: {
    type: 'custom',
    fields: [
      {
        key: 'server_url',
        label: 'Server URL',
        required: true,
        default: 'https://memory-api.ampup.ai',
        helpText:
          "The AmpUp Memory server: https://memory-api.ampup.ai for the hosted service, or your personal server's public URL.",
      },
      {
        key: 'api_key',
        label: 'API Key',
        type: 'password',
        required: false,
        helpText: 'An API key (msk_...) for the server.',
      },
      {
        key: 'org',
        label: 'Org',
        required: false,
        helpText: 'The org whose memory to use, when the key reaches more than one.',
      },
      {
        key: 'team',
        label: 'Team',
        required: false,
        helpText: "A team within the org, to use the team's memory.",
      },
    ],
    // Who the key is: 200 for a key the server takes.
    test: async (z, bundle) => (await z.request({ url: `${server(bundle)}/me`, method: 'GET' })).data,
    // The test's answer is bundle.inputData here.
    connectionLabel: '{{bundle.inputData.user}} ({{bundle.inputData.org}})',
  },
};
