// AmpUp Memory on Zapier: remember a note, search what the memory holds, get advice for a task, and trigger on new
// memories, against the hosted service or a personal server.
const authentication = require('./authentication');
const remember = require('./creates/remember');
const getAdvice = require('./creates/get_advice');
const search = require('./searches/search');
const newMemory = require('./triggers/new_memory');

module.exports = {
  version: require('./package.json').version,
  platformVersion: require('zapier-platform-core').version,
  authentication: authentication.config,
  beforeRequest: authentication.befores,
  afterResponse: authentication.afters,
  triggers: { [newMemory.key]: newMemory },
  searches: { [search.key]: search },
  creates: { [remember.key]: remember, [getAdvice.key]: getAdvice },
};
