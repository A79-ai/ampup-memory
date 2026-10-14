# Local dev loop: the harness stack (Polaris + SeaweedFS in Docker), the engine built on every
# source change, a corpus loaded into one scope and `memstore serve` with MCP at /mcp.
#
#   tilt up                                   # synthetic corpus (memstore gen), scope org
#   tilt up -- --corpus ~/Downloads/corpus     # a corpus of your own (episodes.jsonl, facts.jsonl)
#   tilt down                                 # stops the stack; it keeps no volumes, so data goes too
#
# Locally there is no caller identity: every request reads as group --group, so serve stays on
# 127.0.0.1 (see README, "Engineering brain on a laptop").

config.define_string('corpus', usage='corpus dir with episodes.jsonl and facts.jsonl; default: a generated one')
config.define_string('scope', usage='scope to index and serve (default org)')
config.define_string('port', usage='serve port (default 8080)')
config.define_string('group', usage='group every request reads as (default local)')
cfg = config.parse()

scope = cfg.get('scope', 'org')
port = cfg.get('port', '8080')
group = cfg.get('group', 'local')
corpus = cfg.get('corpus', '')

state = 'claude_corpora/tilt'
B = './target/release/memstore'
# harness/env.sh points the engine at the stack; the index lives apart from ~/.cache/memstore/index.
engine = '. harness/env.sh && export MEMSTORE_INDEX_URI=$PWD/%s/index && ' % state
os.putenv('PATH', os.getenv('HOME') + '/.cargo/bin:' + os.getenv('PATH'))

docker_compose('harness/docker-compose.yml')
for svc in ['s3', 's3-init', 'polaris', 'polaris-init']:
    dc_resource(svc, labels=['stack'])

local_resource(
    'build',
    'cargo build --release',
    deps=['src', 'schemas', 'Cargo.toml', 'Cargo.lock'],
    labels=['engine'],
)

local_resource(
    'smoke',
    engine + B + ' smoke user:tilt',
    resource_deps=['build', 'polaris-init'],
    trigger_mode=TRIGGER_MODE_MANUAL,
    labels=['engine'],
)

if corpus:
    seed = 'C=%s' % corpus
else:
    seed = 'C=%s/corpus; [ -f $C/episodes.jsonl ] || %s gen 42 1000 $C' % (state, B)

# The stack keeps no volumes, so after the stack restarts trigger `load` again (the index is
# rebuilt with it).
local_resource(
    'load',
    engine + 'set -e; ' + seed + '; rm -rf $MEMSTORE_INDEX_URI; ' +
        B + ' load $C; ' + B + ' index ' + scope,
    resource_deps=['build', 'polaris-init'],
    trigger_mode=TRIGGER_MODE_MANUAL,
    labels=['data'],
)

local_resource(
    'serve',
    serve_cmd=engine + 'exec ' + B + ' serve ' + scope + ' ' + port + ' ' + group,
    resource_deps=['load'],
    deps=['target/release/memstore'],
    readiness_probe=probe(tcp_socket=tcp_socket_action(int(port))),
    links=[link('http://localhost:%s/mcp' % port, 'MCP')],
    labels=['engine'],
)
