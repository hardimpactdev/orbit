"""`rollout_conn_server`: give an inner guest a stand-in for its own Conn Server
(`crates/agent/tests/fixtures/rollout_conn_server.py`).

It runs as `conn-server.service` outside the Conn Server release tree: the Hub keeps its provider CLIs current and never
replaces the server. The step returns once the Agent has reported it. It also names the Grok model `core.yaml` approves
as `${grok_model}`, so approving another one edits no proof. The case writes the AI Router's URL to its `router` file.
"""
import shlex

import fleet
import registry
import yaml

SERVER = fleet.CHECKOUT / 'crates' / 'agent' / 'tests' / 'fixtures' / 'rollout_conn_server.py'
CORE_YAML = fleet.CHECKOUT / 'crates' / 'core-yaml' / 'core.yaml'
ENVIRONMENT = '00000000-0000-4000-8000-000000000003'
ANSWERS = ('yes', 'no', 'off')

INSTALL = """
set -eu
test "$(systemctl show -p LoadState --value conn-server.service)" = not-found
home=/var/lib/rollout-proof
useradd --system --user-group --shell /bin/bash --create-home --home-dir "$home" rollout-proof
cd "$home"
cat > serve
cp serve auth
install -d -o rollout-proof -g rollout-proof state
echo {environment} > state/environment-id
echo {answer} > answer
install -o rollout-proof -g rollout-proof -m 0644 /dev/null messages
mkdir -p /opt/rollout-proof
cp -L /usr/bin/python3 /opt/rollout-proof/conn-server
cat > /etc/systemd/system/conn-server.service <<'UNIT'
[Service]
User=rollout-proof
WorkingDirectory=/var/lib/rollout-proof
Environment=PATH=/usr/bin:/bin SHELL=/bin/bash
ExecStart=/opt/rollout-proof/conn-server serve --host 127.0.0.2 --port 3773 --state-dir /var/lib/rollout-proof/state
UNIT
systemctl daemon-reload
systemctl start conn-server
curl --noproxy '*' -fsS --retry 5 --retry-connrefused http://127.0.0.2:3773/health
"""


@registry.step(
    'rollout_conn_server',
    ('setup',),
    {'on', 'answer'},
    lock='global',
    names_node=True,
    binds=lambda args: ('grok_model', 'conn_environment'),
)
def rollout_conn_server(run, args):
    """Install and start the stand-in, which answers a rollout message as `answer` says."""
    answer = str(args['answer'])
    if answer not in ANSWERS:
        return [f'rollout_conn_server: answer must be one of {ANSWERS}']
    script = INSTALL.format(environment=ENVIRONMENT, answer=answer)
    done = run.fleet.sh(args['on'], f'sh -c {shlex.quote(script)}', stdin_text=SERVER.read_text(encoding='utf-8'))
    if done.returncode != 0:
        return [f"rollout_conn_server {args['on']}: {done.stderr.strip()[-300:]}"]
    approved = yaml.safe_load(CORE_YAML.read_text(encoding='utf-8'))['approved']['models']
    run.names['grok_model'] = approved['grok']['grok']
    run.names['conn_environment'] = ENVIRONMENT
    return []
