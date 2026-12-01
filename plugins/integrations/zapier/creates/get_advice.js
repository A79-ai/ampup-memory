const { call } = require('../memory');

module.exports = {
  key: 'get_advice',
  noun: 'Advice',
  display: {
    label: 'Get Advice',
    description: 'Gets what AmpUp Memory learned about this kind of task. Needs a server with a model.',
  },
  operation: {
    inputFields: [
      { key: 'question', label: 'Task', required: true, type: 'text', helpText: 'The task, or the step at hand.' },
      {
        key: 'session_id',
        label: 'Session ID',
        required: false,
        helpText: 'A session to record the advice in, if the Zap started one.',
      },
    ],
    perform: async (z, bundle) => {
      const body = { question: bundle.inputData.question };
      if (bundle.inputData.session_id) body.session_id = bundle.inputData.session_id;
      return call(z, bundle, 'POST', '/advice', body);
    },
    sample: { situation: 'Deploy a service change to production', advice: '## Steps\n1. ...' },
    outputFields: [
      { key: 'situation', label: 'Situation' },
      { key: 'advice', label: 'Advice' },
    ],
  },
};
