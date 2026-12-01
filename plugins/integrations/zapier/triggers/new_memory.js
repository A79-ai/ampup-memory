const { row, passage } = require('../memory');

// Polls for the newest memories, newest first; Zapier fires once for each id it hasn't seen.
module.exports = {
  key: 'new_memory',
  noun: 'Memory',
  display: {
    label: 'New Memory',
    description: 'Triggers when a note is remembered (or, optionally, anything new arrives in the memory).',
  },
  operation: {
    type: 'polling',
    inputFields: [
      {
        key: 'all_sources',
        label: 'All Sources',
        required: false,
        type: 'boolean',
        default: 'false',
        helpText:
          'Off: only notes remembered through the API, agents and Zaps. On: also what connectors and imports add.',
      },
    ],
    perform: async (z, bundle) => {
      const all = bundle.inputData.all_sources === true || bundle.inputData.all_sources === 'true';
      // A remembered note's source starts with `mcp:`, the kind the passage query filters on.
      const query = { find: 'passages', limit: 50 };
      if (!all) query.evidence = { source: ['mcp'] };
      const found = await row(z, bundle, '/query', query);
      // An ended session's record is kept as a note too; it isn't something anyone remembered.
      const isSession = (p) => String(p.source || '').includes(':memstore:session:');
      return ((found && found.results) || []).filter((p) => !isSession(p)).map(passage);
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
      { key: 'text', label: 'Text' },
      { key: 'source', label: 'Source' },
      { key: 'occurred_at', label: 'When' },
    ],
  },
};
