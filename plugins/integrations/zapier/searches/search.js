const { row, passage } = require('../memory');

module.exports = {
  key: 'search',
  noun: 'Memory',
  display: {
    label: 'Search Memory',
    description: 'Finds notes and facts in AmpUp Memory that match a query.',
  },
  operation: {
    inputFields: [
      { key: 'query', label: 'Query', required: true, helpText: 'What to look for.' },
      {
        key: 'max_results',
        label: 'Max Results',
        required: false,
        type: 'integer',
        default: '10',
        helpText: 'How many notes, and how many facts, at most (1 to 50).',
      },
    ],
    // Source text first (searchable from the moment a note is saved), then the facts a model extracted from it.
    perform: async (z, bundle) => {
      const k = Math.max(1, Math.min(50, parseInt(bundle.inputData.max_results || '10', 10) || 10));
      const query = bundle.inputData.query;
      const [facts, found] = await Promise.all([
        row(z, bundle, '/search', query, k),
        row(z, bundle, '/query', { find: 'passages', text: query, limit: k }),
      ]);
      return [
        ...((found && found.results) || []).map(passage),
        // A weak fact is only the nearest to a query nothing matched well: left out.
        ...(facts || [])
          .filter((f) => !f.weak)
          .map((f) => ({
            id: f.fact_id,
            kind: 'fact',
            text: `${f.entity} ${f.predicate}: ${typeof f.value === 'string' ? f.value : JSON.stringify(f.value)}`,
            source: (f.source_episodes || []).join(','),
            // When it became true, in microseconds since the epoch.
            occurred_at: typeof f.valid_from === 'number' ? new Date(f.valid_from / 1000).toISOString() : f.valid_from,
          })),
      ];
    },
    sample: {
      id: '9b26c2aadfb65ce3#0',
      kind: 'passage',
      text: 'Deploy billing with ./deploy.sh billing. Never from a laptop on Fridays.',
      source: 'mcp:remember_memory:amy@example.com:zapier',
      occurred_at: '2026-11-30T17:46:47.829695Z',
    },
    outputFields: [
      { key: 'id', label: 'ID' },
      { key: 'kind', label: 'Kind' },
      { key: 'text', label: 'Text' },
      { key: 'source', label: 'Source' },
      { key: 'occurred_at', label: 'When' },
    ],
  },
};
