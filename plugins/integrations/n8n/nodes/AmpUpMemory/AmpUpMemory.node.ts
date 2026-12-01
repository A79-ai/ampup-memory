import type {
	IDataObject,
	IExecuteFunctions,
	INodeExecutionData,
	INodeType,
	INodeTypeDescription,
} from 'n8n-workflow';
import { NodeApiError, NodeConnectionTypes, NodeOperationError } from 'n8n-workflow';

import { call, CREDENTIAL, row } from './transport';

// AmpUp Memory in a workflow: remember a note, search what the memory holds, ask for advice, and run a task as a
// session whose outcome teaches the next one. With `usableAsTool`, an AI Agent can call the same operations as a
// tool.
export class AmpUpMemory implements INodeType {
	description: INodeTypeDescription = {
		displayName: 'AmpUp Memory',
		name: 'ampUpMemory',
		icon: { light: 'file:ampupMemory.svg', dark: 'file:ampupMemory.dark.svg' },
		group: ['transform'],
		version: [1],
		subtitle: '={{$parameter["operation"]}}',
		description: 'Remember, search and get advice from AmpUp Memory',
		defaults: { name: 'AmpUp Memory' },
		inputs: [NodeConnectionTypes.Main],
		outputs: [NodeConnectionTypes.Main],
		usableAsTool: true,
		credentials: [{ name: CREDENTIAL, required: true }],
		properties: [
			{
				displayName: 'Operation',
				name: 'operation',
				type: 'options',
				noDataExpression: true,
				options: [
					{
						name: 'End Session',
						value: 'endSession',
						description: 'End a session with how it went, so the memory learns from it',
						action: 'End a session',
					},
					{
						name: 'Get Advice',
						value: 'getAdvice',
						description: 'What the memory learned about this kind of task',
						action: 'Get advice for a task',
					},
					{
						name: 'Remember',
						value: 'remember',
						description: 'Save a note to the memory',
						action: 'Remember a note',
					},
					{
						name: 'Search',
						value: 'search',
						description: 'Find facts and source text that match a query',
						action: 'Search the memory',
					},
					{
						name: 'Start Session',
						value: 'startSession',
						description: 'Start a session for a task and get its opening advice',
						action: 'Start a session',
					},
				],
				default: 'remember',
			},

			// Remember
			{
				displayName: 'Text',
				name: 'text',
				type: 'string',
				typeOptions: { rows: 4 },
				required: true,
				default: '',
				description: 'What to remember, in plain words',
				displayOptions: { show: { operation: ['remember'] } },
			},
			{
				displayName: 'Source',
				name: 'source',
				type: 'string',
				default: 'n8n',
				description: 'A short label for where the note came from, kept with it',
				displayOptions: { show: { operation: ['remember'] } },
			},
			{
				displayName: 'Only Me',
				name: 'mine',
				type: 'boolean',
				default: false,
				description:
					"Whether only the key's owner may read the note. Off, everyone who reads the memory may.",
				displayOptions: { show: { operation: ['remember'] } },
			},

			// Search
			{
				displayName: 'Query',
				name: 'query',
				type: 'string',
				required: true,
				default: '',
				description: 'What to look for',
				displayOptions: { show: { operation: ['search'] } },
			},
			{
				displayName: 'Max Results',
				name: 'maxResults',
				type: 'number',
				typeOptions: { minValue: 1, maxValue: 50 },
				default: 10,
				description: 'How many facts, and how many passages of source text, at most',
				displayOptions: { show: { operation: ['search'] } },
			},

			// Get advice
			{
				displayName: 'Task',
				name: 'question',
				type: 'string',
				required: true,
				default: '',
				description: 'The task, or the step at hand',
				displayOptions: { show: { operation: ['getAdvice'] } },
			},
			{
				displayName: 'Session ID',
				name: 'sessionId',
				type: 'string',
				default: '',
				description: 'A session from Start Session, to record the advice in it',
				displayOptions: { show: { operation: ['getAdvice'] } },
			},
			{
				displayName: 'Moment',
				name: 'moment',
				type: 'options',
				default: '',
				description: 'Where in the task the workflow is',
				options: [
					{ name: 'Choosing an Approach', value: 'fork' },
					{ name: 'Done', value: 'done' },
					{ name: 'Next Step', value: 'next' },
					{ name: 'Start', value: '' },
					{ name: 'Stuck', value: 'stuck' },
				],
				displayOptions: { show: { operation: ['getAdvice'] } },
			},

			// Start session
			{
				displayName: 'Task',
				name: 'context',
				type: 'string',
				required: true,
				default: '',
				description: 'The task this session is for',
				displayOptions: { show: { operation: ['startSession'] } },
			},
			{
				displayName: 'Harness',
				name: 'harness',
				type: 'string',
				default: 'n8n',
				description: 'What runs the session, as the memory reports it',
				displayOptions: { show: { operation: ['startSession'] } },
			},

			// End session
			{
				displayName: 'Session ID',
				name: 'sessionId',
				type: 'string',
				required: true,
				default: '',
				description: 'The session from Start Session',
				displayOptions: { show: { operation: ['endSession'] } },
			},
			{
				displayName: 'Outcome',
				name: 'outcome',
				type: 'string',
				default: '',
				description: 'What came of it, in a few words',
				displayOptions: { show: { operation: ['endSession'] } },
			},
			{
				displayName: 'Reward',
				name: 'reward',
				type: 'options',
				default: 'none',
				description: 'How it went, if you know now',
				options: [
					{ name: 'Not Known Yet', value: 'none' },
					{ name: 'Succeeded', value: '1' },
					{ name: 'Partly', value: '0' },
					{ name: 'Failed', value: '-1' },
				],
				displayOptions: { show: { operation: ['endSession'] } },
			},
			{
				displayName: 'Transcript',
				name: 'transcript',
				type: 'string',
				typeOptions: { rows: 4 },
				default: '',
				description: 'What happened in the session',
				displayOptions: { show: { operation: ['endSession'] } },
			},
		],
	};

	async execute(this: IExecuteFunctions): Promise<INodeExecutionData[][]> {
		const items = this.getInputData();
		const out: INodeExecutionData[] = [];
		for (let i = 0; i < items.length; i++) {
			try {
				const json = await run(this, i);
				out.push({ json, pairedItem: { item: i } });
			} catch (error) {
				if (this.continueOnFail()) {
					out.push({ json: { error: (error as Error).message }, pairedItem: { item: i } });
					continue;
				}
				// The server's reason, and what to do about it, stay on the error.
				throw new NodeOperationError(this.getNode(), error as Error, {
					itemIndex: i,
					description: (error as NodeApiError).description ?? undefined,
				});
			}
		}
		return [out];
	}
}

async function run(ctx: IExecuteFunctions, i: number): Promise<IDataObject> {
	const operation = ctx.getNodeParameter('operation', i) as string;
	const str = (name: string) => String(ctx.getNodeParameter(name, i, '') ?? '').trim();
	switch (operation) {
		case 'remember': {
			const body: IDataObject = { source: str('source') || 'n8n', body: str('text') };
			if (!body.body)
				throw new NodeOperationError(ctx.getNode(), 'Nothing to remember', { itemIndex: i });
			if (ctx.getNodeParameter('mine', i, false)) body.mine = true;
			return call(ctx, i, 'POST', '/remember', body);
		}
		case 'search': {
			const query = str('query');
			const limit = Number(ctx.getNodeParameter('maxResults', i, 10));
			// Facts need a model to extract them; source text is searchable from the moment it is saved. Ask for
			// both, as the memory's own search does.
			const [facts, passages] = await Promise.all([
				row(ctx, i, '/search', query, limit),
				row(ctx, i, '/query', { find: 'passages', text: query, limit }),
			]);
			const found = ((passages as IDataObject | null)?.results as IDataObject[] | undefined) ?? [];
			return {
				query,
				// A weak fact is only the nearest to a query nothing matched well: left out.
				facts: ((facts as IDataObject[] | null) ?? []).filter((f) => !f.weak),
				passages: found.map((p) => ({
					id: p.id,
					text: p.snippet,
					source: p.source,
					occurred_at: p.occurred_at,
				})),
			};
		}
		case 'getAdvice': {
			const body: IDataObject = { question: str('question') };
			if (str('sessionId')) body.session_id = str('sessionId');
			if (str('moment')) body.moment = str('moment');
			return call(ctx, i, 'POST', '/advice', body);
		}
		case 'startSession':
			return call(ctx, i, 'POST', '/sessions', {
				context: str('context'),
				harness: str('harness') || 'n8n',
			});
		case 'endSession': {
			const body: IDataObject = { session_id: str('sessionId') };
			if (str('outcome')) body.outcome = str('outcome');
			if (str('transcript')) body.transcript = str('transcript');
			const reward = str('reward');
			if (reward && reward !== 'none') body.reward = Number(reward);
			return call(ctx, i, 'POST', '/sessions/end', body);
		}
		default:
			throw new NodeOperationError(ctx.getNode(), `Unknown operation: ${operation}`, {
				itemIndex: i,
			});
	}
}
