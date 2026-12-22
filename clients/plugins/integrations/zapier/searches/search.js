const { row } = require('../memory');

// Microseconds since the epoch, as an RFC 3339 time.
const instant = (us) => (typeof us === 'number' ? new Date(us / 1000).toISOString() : us);

module.exports = {
  key: 'search',
  noun: 'Memory',
  display: {
    label: 'Search Memory',
    description: 'Finds notes and other source text in AmpUp Memory that match a query, and the facts linked to them.',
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
    // One search: what the query names and the source text that matches first (searchable from the moment a note is
    // saved), then the facts a graph walk reached from them.
    perform: async (z, bundle) => {
      const k = Math.max(1, Math.min(50, parseInt(bundle.inputData.max_results || '10', 10) || 10));
      let found = (await row(z, bundle, '/search', bundle.inputData.query, k)) || {};
      // A server before this answers its facts alone, as a list.
      if (Array.isArray(found)) found = { hits: found };
      return [
        ...[...(found.named || []), ...(found.passages || [])].slice(0, k).map((p) => ({
          id: p.episode_id,
          kind: 'passage',
          text: p.text,
          source: p.source,
          occurred_at: instant(p.occurred_at),
        })),
        // A weak fact is only the nearest to a query nothing matched well: left out.
        ...(found.hits || [])
          .filter((f) => !f.weak)
          .slice(0, k)
          .map((f) => ({
            id: f.fact_id,
            kind: 'fact',
            text: `${f.entity} ${f.predicate}: ${typeof f.value === 'string' ? f.value : JSON.stringify(f.value)}`,
            source: (f.source_episodes || []).join(','),
            // When it became true.
            occurred_at: instant(f.valid_from),
          })),
      ];
    },
    sample: {
      id: '9b26c2aadfb65ce3a1f0d4e8c7b2965e0d3f8a1c4b7e2d9f6a0c3b5e8d1f4a72',
      kind: 'passage',
      text: 'Deploy billing with ./deploy.sh billing. Never from a laptop on Fridays.',
      source: 'mcp:remember_memory:amy@example.com:zapier',
      occurred_at: '2026-11-30T17:46:47.829Z',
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
