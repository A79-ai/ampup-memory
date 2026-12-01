const { call } = require('../memory');

module.exports = {
  key: 'remember',
  noun: 'Memory',
  display: {
    label: 'Remember',
    description: 'Saves a note to AmpUp Memory, so later runs and agents can find it.',
  },
  operation: {
    inputFields: [
      { key: 'text', label: 'Text', required: true, type: 'text', helpText: 'What to remember, in plain words.' },
      {
        key: 'source',
        label: 'Source',
        required: false,
        default: 'zapier',
        helpText: 'A short label for where the note came from, kept with it.',
      },
      {
        key: 'only_me',
        label: 'Only Me',
        required: false,
        type: 'boolean',
        default: 'false',
        helpText: "Only the key's owner may read the note. Off, everyone who reads the memory may.",
      },
    ],
    perform: async (z, bundle) => {
      const body = { source: (bundle.inputData.source || '').trim() || 'zapier', body: bundle.inputData.text };
      if (bundle.inputData.only_me === true || bundle.inputData.only_me === 'true') body.mine = true;
      return call(z, bundle, 'POST', '/remember', body);
    },
    sample: {
      episode_id: '9b26c2aadfb65ce3d4c1f0e8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8',
      scope: 'org',
      readers: 'everyone who reads org',
    },
    outputFields: [
      { key: 'episode_id', label: 'Episode ID' },
      { key: 'scope', label: 'Scope' },
      { key: 'readers', label: 'Readers' },
    ],
  },
};
