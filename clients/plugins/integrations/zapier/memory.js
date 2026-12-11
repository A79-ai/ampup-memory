// Calls to the AmpUp Memory server named in the connection.
const { server } = require('./authentication');

const call = async (z, bundle, method, path, body) => {
  const response = await z.request({ url: server(bundle) + path, method, body });
  return response.data;
};

// The read routes' row protocol: one row in, that row's value out.
const row = async (z, bundle, path, ...args) => {
  const answer = await call(z, bundle, 'POST', path, { data: [[0, ...args]] });
  const value = answer.data[0][1];
  if (value && typeof value === 'object' && !Array.isArray(value) && Object.keys(value).length === 1 && value.error) {
    throw new z.errors.Error(String(value.error), 'AmpUpMemoryError');
  }
  return value;
};

// A passage of source text as Zapier sees it: its id is the episode's and chunk's, stable across polls.
const passage = (p) => ({
  id: p.id,
  kind: 'passage',
  text: p.snippet,
  source: p.source,
  occurred_at: p.occurred_at,
});

module.exports = { call, row, passage };
