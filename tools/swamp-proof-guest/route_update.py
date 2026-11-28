"""route.update on the signed executor: a private Route's domain change, on the clone fixture.

A name inside the Node's TLD moves no DNS record (private DNS answers the whole TLD); a name outside it moves the VPN Node's
records with route.destroy's guarded `dns.publish_records` (the catalog guarded by its canonical digest, as on main), and waits the
DNS grace; the production suffix's answer on the VPN Node must stay the same. The fixture's clones
serve `src`, which holds no composer.json, so they write no APP_URL line and no .env: the shape the engine admits. The engine
composes host primitives (RouteUpdateEngineFlow): the old name's staging leaf leaves with `file.ensure` after the lasting
Caddyfile's `config.apply`, and `http.probe` reads Caddy without the old name. The target clone serves a known page, which each
name must answer while it is the Route's."""
import time

from clone_lifecycle import EXECUTOR_UNIT, TERMINAL, require, wait_for
from route_lifecycle import CADDYFILE, READS, VPN_NODE, RouteLane, traced

FAULT_LINE = '# proof: a change the Gateway did not render'
PROBE_TABLE = 'orbit_proof_probe'
GRACE_MS = 31_000


class UpdateLane(RouteLane):
    KINDS = ('instance.create', 'instance.destroy', 'route.update')

    def __init__(self, run, fleet_contract):
        super().__init__(run, fleet_contract)
        self.host_family = True
        self.tld = None
        self.known = None

    def tld_domain(self, name):
        if self.tld is None:
            self.tld = self.db(f'SELECT tld FROM nodes WHERE id={self.node_id}')[0]['tld']
            require(self.tld, 'the Route Node has no TLD')
        return f'{name}-{self.prefix.removeprefix("proof-clones-")}.{self.tld}'

    def in_tld(self, state):
        """A name inside the TLD: served, its leaf in place, and answered by the TLD's record, not a record of its own."""
        return state['caddy_lines'] > 0 and state['caddy_admin'] and state['leaf_paths'] == 1 and state['dns_record_lines'] == 0 \
            and state['dns_answers'] > 0 and state['dns_address'] == self.node_ip and state['https'] != '000'

    def serving(self, domain, state):
        """The name is served, with its leaf, the DNS answer it should have, and the target clone's known page at that answer."""
        named = self.in_tld(state) if domain.endswith('.' + self.tld) else self.present(state)
        return named and self.body(domain, state['dns_address'] or self.node_ip) == ('200', self.known)

    def gone(self, state):
        return state['caddy_lines'] == 0 and not state['caddy_admin']

    def set_host_family(self, enabled):
        """The fallback: the Route Node's executor without the `host` family reports none of the primitives the engine composes
        (an executor before them), so admission takes the whole update to Swamp."""
        if self.host_family is not enabled:
            self.put(self.node, '/etc/orbit/executor/enabled', self.FAMILY + '\n' + (self.FAMILIES if enabled else self.FAMILIES.replace('host\n', '')))
            self.guest(self.node, 'sh', '-c', 'systemctl reset-failed "$1" 2>/dev/null || :', 'sh', EXECUTOR_UNIT)
            self.systemctl(self.node, 'restart', EXECUTOR_UNIT)
            self.host_family = enabled
        return wait_for(lambda: (found := self.helper('capabilities', self.node_id)) and 'proof.noop' in found['actions']
                        and all((action in found['actions']) is enabled for action in ('account.read', 'file.read', 'config.apply', 'http.probe')) and found,
                        f'the Route Node did not report host ({enabled})', 20)

    @traced
    def route_create_tld(self, name, clone):
        """The clone's own Route under a name inside the Node's TLD. The fixture checks first that no Route has it."""
        domain = self.tld_domain(name)
        require(not self.db(f"SELECT id FROM routes WHERE domain='{domain}'"), f'{domain} already exists')
        instance = self.clones[clone]['instance']
        row = self.admitted('POST', 'routes', {'instance_id': instance, 'domain': domain}, name + '-route-create')
        self.terminal(int(row['id']), seconds=240)
        route = int(self.db(f"SELECT id FROM routes WHERE domain='{domain}'")[0]['id'])
        scope = f'app-instance-{instance}'
        state = wait_for(lambda: self.in_tld(found := self.state(domain, scope)) and found, f'Route {domain} does not answer', 40, interval=1)
        self.routes_made[name] = {'domain': domain, 'route': route, 'instance': instance, 'scope': scope, 'create': int(row['id']), 'https': state['https']}
        # The known page behind this Route: every later name of it must answer exactly this.
        self.serve_known(self.routes_made[name])
        self.known = self.routes_made[name]['token']
        require(self.serving(domain, state), f'Route {domain} does not answer its known page')
        self.record(name + '-route-create', {**self.routes_made[name], 'state': state})

    def published(self, operation, step):
        def found():
            rows = [row for row in self.steps(operation) if row['name'] == step]
            return rows[0] if rows and rows[0]['first_sent_ms'] else None
        return wait_for(found, f'route.update {operation} did not publish {step}', 120, interval=0.25)

    def step_done(self, operation, step, seconds=180):
        def found():
            rows = [row for row in self.steps(operation) if row['name'] == step]
            return rows[0] if rows and rows[0]['status'] == 'done' else None
        return wait_for(found, f'route.update {operation} did not finish {step}', seconds, interval=0.05)

    def first_lasting_write(self, operation):
        """The first `config.apply` of the lasting phase (`final-<node>-…`): the first step after the cutover that takes the Node's
        publication lock. The publication's own Caddyfile write is done by then, so holding the lock from here stops the lasting
        phase at a deterministic boundary while the executor stays alive."""
        writes = [row for row in self.steps(operation) if row['name'].startswith(f'final-{self.node_id}-') and row['action'] == 'config.apply']
        require(writes, f'route.update {operation} has no lasting config.apply')
        # The rows come in step order (`steps` orders them by id) and carry no id of their own.
        return writes[0]['name']

    def hold_after_publication(self, operation):
        """Holds the publication lock once the side-by-side Caddyfile is written, so the lasting phase waits on it."""
        self.step_done(operation, f'site-{self.node_id}-caddy', seconds=240)
        self.hold_publication()
        lasting = self.first_lasting_write(operation)
        require(next(row for row in self.steps(operation) if row['name'] == lasting)['status'] != 'done',
                f'route.update {operation} wrote {lasting} before the publication lock was held')
        return lasting

    def engine_receipts(self, summary, operation):
        """Reads and polls (`file.read`, `account.read`, `http.probe`) bypass the executor's journal: their Gateway receipt is the
        evidence. A link removal that its read made unneeded is done without an order. Every write opened once and journaled its one
        result: `tls.ensure_csr` answers `output`, the host writes `applied`."""
        journal = self.route_journal(operation, self.node_id) + self.route_journal(operation, VPN_NODE)
        for step in (step for step in summary['steps'] if step['target'] != 'gateway' and step['first_sent_ms'] is not None):
            if step['action'] in READS:
                require(step['status'] == 'done' and step['error_code'] is None and step['output'] is not None,
                        f'read step {step["name"]} of {operation} has no successful Gateway receipt: {step}')
                continue
            mine = [entry for entry in journal if entry['operation'] == f'{operation}:{step["name"]}']
            require(sum(entry['record'] == 'open' for entry in mine) == 1
                    and [entry['outcome']['status'] for entry in mine if entry['record'] == 'done'] in (['applied'], ['output']),
                    f'step {step["name"]} of {operation} did not execute once in the Node journal: {mine}')
        skipped = [step['name'] for step in summary['steps'] if step['target'] != 'gateway' and step['first_sent_ms'] is None and not step['on_failure']]
        require(all('-unlink-' in name for name in skipped), f'{operation} skipped Node steps other than a link removal: {skipped}')
        return journal

    def admit_update(self, route, domain, key):
        return self.admitted('PATCH', f'routes/{route}', {'domain': domain}, key)

    def dropped_withdraw(self, route, domain, key, sibling):
        """A lost receipt after the cutover: the lasting phase's first `config.apply` waits on the held publication lock until the
        engine stops, then runs and its receipt is dropped. The same request answers the same Operation, which stays open, and the
        resent order repeats the journal's stored result."""
        try:
            admitted = self.admit_update(route, domain, key)
            operation = int(admitted['id'])
            step = self.hold_after_publication(operation)
            action = 'config.apply'
            dispatch = self.published(operation, step)
            require(dispatch['sends'] == 1, f'route.update {operation} resent {step} before the fault')
            queued = wait_for(lambda: self.helper('pending-order', self.node_id, operation, self.node_id, step, action),
                              f'route.update {operation} had no signed {step} order on JetStream', 5)
            self.systemctl('gateway', 'stop', 'orbit-gateway-engine.service')
            self.release_publication()
            dropped = wait_for(lambda: self.helper('drop-receipt', self.node_id, operation, self.node_id, step, action),
                               f'route.update {operation} did not leave the expected queued receipt', 50)
            row = self.db(f'SELECT status FROM operations WHERE id={operation}')[0]
            replay = self.admit_update(route, domain, key)
            steps = {row['name']: row for row in self.steps(operation)}
            fence = {'operation_open': row['status'] not in TERMINAL, 'replay_same_operation': replay['id'] == operation,
                     'step_not_done': steps[step]['status'] != 'done', 'cutover_committed': steps['cutover']['status'] == 'done',
                     'withdrawal_not_sent': all(row['first_sent_ms'] is None for name, row in steps.items() if name.startswith(f'withdraw-{self.node_id}-'))}
            require(all(fence.values()), f'route.update {operation} did not keep its fence without a receipt: '
                    + ', '.join(name for name, held in fence.items() if not held))
            return admitted, {'step': step, 'dispatch': dispatch, 'queued_signed_order': queued, 'dropped': dropped, 'operation_while_fenced': row,
                              'fence': fence, 'sibling_while_fenced': self.healthy(sibling)}
        finally:
            self.release_publication()
            self.systemctl('gateway', 'start', 'orbit-gateway-engine.service')

    def failed_before_cutover(self, route, old, domain, key, sibling):
        """A failure before the cutover: the Gateway's probe of the new name cannot reach the Route Node (its TLS port drops the
        Gateway's address only), so the probe fails after the side-by-side site was published. The cutover never commits: the old
        Route stays authoritative and answers its known page, and the replacement is not active. The fault alone is then removed."""
        self.guest(self.node, 'sh', '-c', 'if nft list table inet "$1" >/dev/null 2>&1; then exit 1; fi', 'sh', PROBE_TABLE)
        try:
            self.guest(self.node, 'nft', '-f', '-', stdin=f'''table inet {PROBE_TABLE} {{
  chain input {{ type filter hook input priority -10; ip saddr {self.gateway_address} tcp dport 443 drop; }}
}}
''')
            operation = int(self.admit_update(route, domain, key + '-probe')['id'])
            terminal = self.terminal(operation, expect='failed', seconds=180)
            routes = self.db(f"SELECT id,domain,status,sites_published FROM routes WHERE id={route} OR domain='{domain}' ORDER BY id")
            old_state = self.state(old, self.routes_made_scope)
            served = self.serving(old, old_state)
        finally:
            self.guest(self.node, 'sh', '-c', 'nft delete table inet "$1" 2>/dev/null || :', 'sh', PROBE_TABLE)
        summary = self.operation(operation, 'engine')
        steps = {step['name']: step for step in summary['steps']}
        require(steps['probe-0']['status'] == 'failed' and steps[f'site-{self.node_id}-caddy']['status'] == 'done' and steps['cutover']['status'] != 'done'
                and routes[0]['id'] == route and routes[0]['status'] == 'active' and all(r['status'] != 'active' for r in routes[1:]) and served,
                f'route.update {operation} did not stop before its cutover with the old Route authoritative and serving: {routes} {old_state}')
        return {'operation': summary, 'error_code': terminal['error_code'], 'failed_step': terminal.get('failed_step'), 'routes': routes,
                'old_name_state': old_state, 'old_name_known_page': served, 'sibling': self.healthy(sibling)}

    def without_guarded_dns(self, route, domain, key):
        """The VPN Node reports dns.publish_records but not its guarded input: admission takes the whole update to Swamp."""
        self.systemctl('gateway', 'restart', EXECUTOR_UNIT)
        wait_for(lambda: 'dns.guarded_records' in self.helper('capabilities', VPN_NODE)['features'], 'the VPN Node did not report again', 20)
        report = self.helper('report-without-feature', VPN_NODE, 'dns.guarded_records')
        require('dns.publish_records' in report['actions'] and 'dns.guarded_records' not in report['features'],
                'the VPN Node report still lists the guarded DNS input')
        try:
            admitted = self.admit_update(route, domain, key)
        finally:
            self.systemctl('gateway', 'restart', EXECUTOR_UNIT)
        return admitted, report

    def prod_dns(self):
        """The VPN Node's answer for a name under the production suffix (`*.nested-prod`): the app-prod Node's address. An update
        rewrites the whole records and catalog, so this answer must be the same before and after it."""
        row = self.db("SELECT tld, wireguard_ip FROM nodes WHERE tld='nested-prod'")
        require(row and row[0]['wireguard_ip'], 'the nested fleet has no production suffix Node')
        name = f"proof-{self.prefix.removeprefix('proof-clones-')}.{row[0]['tld']}"
        answer = self.guest('gateway', 'dig', '+short', '+time=3', '+tries=1', f'@{self.gateway_address}', name).split()
        require(answer == [row[0]['wireguard_ip']], f'the VPN Node answered {name} with {answer}, not {row[0]["wireguard_ip"]}')
        return {'name': name, 'expected': row[0]['wireguard_ip'], 'answer': answer}

    def failed_after_cutover(self, route, old, domain, key, sibling):
        """A failure after the cutover: the lasting phase waits on the held publication lock after it read the Caddyfile, and the
        Node's Caddyfile gets a change the Gateway did not render, so the guarded lasting write refuses (`owned_revision_conflict`).
        The replacement stays authoritative; the fault alone is removed, and a retry runs forward."""
        original = None
        try:
            operation = int(self.admit_update(route, domain, key + '-partial')['id'])
            lasting = self.hold_after_publication(operation)
            require(lasting == f'final-{self.node_id}-caddy', f'route.update {operation} writes pools in its lasting phase: {lasting}')
            self.step_done(operation, f'final-{self.node_id}-read-caddy')
            original = self.guest(self.node, 'sha256sum', CADDYFILE).split()[0]
            self.guest(self.node, 'sh', '-eu', '-c', 'printf "%s\\n" "$2" >> "$1"', 'sh', CADDYFILE, FAULT_LINE)
        finally:
            self.release_publication()
        try:
            terminal = self.terminal(operation, expect='failed', seconds=180)
        finally:
            self.guest(self.node, 'sh', '-eu', '-c', 'tail -n 1 "$1" | grep -qxF -- "$2" && sed -i "\\$d" "$1" || :', 'sh', CADDYFILE, FAULT_LINE)
        require(original is None or self.guest(self.node, 'sha256sum', CADDYFILE).split()[0] == original, 'the Caddyfile fault was not removed exactly')
        summary = self.operation(operation, 'engine')
        steps = {step['name']: step for step in summary['steps']}
        routes = self.db(f"SELECT id,domain,status FROM routes WHERE id={route} OR domain='{domain}' ORDER BY id")
        refused = steps[f'final-{self.node_id}-caddy']
        require(steps['cutover']['status'] == 'done' and refused['status'] == 'failed' and refused['error_code'] == 'owned_revision_conflict'
                and terminal['error_code'] == 'route.withdraw_failed' and [r['status'] for r in routes] == ['retiring', 'active'],
                f'route.update {operation} did not fail after its cutover with the replacement kept authoritative: {terminal} {routes}')
        return {'operation': summary, 'error_code': terminal['error_code'], 'failed_step': terminal.get('failed_step'), 'routes': routes,
                'sibling': self.healthy(sibling)}

    @traced
    def route_update(self, name, to, via, sibling, fault=None, dns=False):
        require(via in ('engine', 'swamp') and fault in (None, 'receipt', 'partial', 'probe', 'feature')
                and (fault is None or (fault == 'feature') == (via == 'swamp')), 'invalid route update case')
        made = self.routes_made[name]
        route, old, scope = made['route'], made['domain'], made['scope']
        self.routes_made_scope = scope
        # Outside the TLD the name has its own DNS record, which the update moves.
        new = self.domain(to) if dns else self.tld_domain(to)
        require(not self.db(f"SELECT id FROM routes WHERE domain='{new}'"), f'{new} already exists')
        sibling_before = self.healthy(sibling)
        prod_before = self.prod_dns() if dns else None
        # A Swamp case either lacks the host primitives on the Route Node, or keeps them there and its VPN Node lacks the guarded DNS
        # input (`feature`).
        self.set_host_family(via == 'engine' or fault == 'feature')
        before = {'old': self.state(old, scope), 'new': self.state(new, scope)}
        require(self.serving(old, before['old']) and self.gone(before['new']), f'Route {old} does not serve its known page alone before its update')
        key = f'{name}-{to}-route-update'
        failed = {'partial': self.failed_after_cutover, 'probe': self.failed_before_cutover}[fault](route, old, new, key, sibling) \
            if fault in ('partial', 'probe') else None
        started = time.monotonic()
        cli = interrupted = report = None
        if fault == 'receipt':
            admitted, interrupted = self.dropped_withdraw(route, new, key, sibling)
        elif fault in ('partial', 'probe'):
            # The forward retry: the same command again, with the fault removed.
            admitted = self.admit_update(route, new, key + '-retry')
        elif fault == 'feature':
            admitted, report = self.without_guarded_dns(route, new, key)
        elif via == 'engine' and not dns:
            admitted, cli = self.cli_destroy(['route:update', str(route), '--domain=' + new], 'route.update', route), True
        else:
            admitted = self.admit_update(route, new, key)
        operation = int(admitted['id'])
        sibling_during = self.healthy(sibling)
        self.terminal(operation, seconds=300)
        elapsed = round((time.monotonic() - started) * 1000)
        cli = self.cli_end(operation) if cli else None
        summary = self.operation(operation, via)
        after = {'old': self.state(old, scope), 'new': self.state(new, scope)}
        prod_after = self.prod_dns() if dns else None
        replacement = self.db(f"SELECT id,status FROM routes WHERE domain='{new}'")
        staging = self.guest(self.node, 'sh', '-c', 'find "$1" -maxdepth 1 -name "$2" | wc -l', 'sh', '/etc/caddy/orbit-certificates', scope + '-hostname-change')
        require(self.serving(new, after['new']) and self.gone(after['old']) and [r['status'] for r in replacement] == ['active']
                and not self.db(f"SELECT id FROM routes WHERE id={route}") and staging == '0',
                f'route.update {operation} did not move {old} to {new}: {after} {replacement} staging {staging}')
        result = {'route': route, 'replacement': replacement[0]['id'], 'old': old, 'new': new, 'operation': summary, 'before': before, 'after': after,
                  'known_page': {'old_before': '200', 'new_after': '200', 'token': self.known}, 'fault': fault, 'dns_move': dns,
                  'sibling': {'domain': self.routes_made[sibling]['domain'], 'before': sibling_before, 'during': sibling_during, 'after': self.healthy(sibling)},
                  'prod_dns': {'before': prod_before, 'after': prod_after}, 'request_through_terminal_ms': elapsed, 'failure': failed, 'interrupted': interrupted, 'cli': cli, 'report_without_feature': report}
        if via == 'engine':
            steps = {step['name']: step for step in summary['steps']}
            node = self.node_id
            finals = [step for name, step in steps.items() if name.startswith(f'final-{node}-') and step['first_sent_ms'] is not None]
            require(all(step['status'] == 'done' for step in steps.values()) and finals
                    and {f'final-{node}-caddy', f'withdraw-{node}-caddy', f'withdraw-{node}-check', f'sibling-{node}', f'lasting-{node}-accounts'} <= set(steps),
                    f'route.update {operation} did not finish its engine steps')
            first_final = min(step['first_sent_ms'] for step in finals)
            if fault == 'partial':
                require('cutover' not in steps and not any(name.startswith(('csr-', 'sign-', 'site-', 'probe-', 'dns-')) for name in steps),
                        f'the retry {operation} ran pre-cutover steps')
            else:
                require({'cutover', f'site-{node}-caddy', f'site-{node}-accounts', 'probe-0'} <= set(steps)
                        and first_final >= steps['cutover']['done_ms'] >= steps['probe-0']['done_ms']
                        and min(step['first_sent_ms'] for name, step in steps.items() if name.startswith('csr-')) >= steps[f'site-{node}-accounts']['done_ms'],
                        f'route.update {operation} did not check its accounts first, probe before its cutover and write the lasting site after it')
            require(steps[f'withdraw-{node}-check']['first_sent_ms'] >= steps[f'withdraw-{node}-caddy']['done_ms'] >= steps[f'final-{node}-caddy']['done_ms'],
                    f'route.update {operation} withdrew the old name before its lasting Caddyfile')
            if dns:
                require('dns-0' in steps and 'grace' in steps and steps['cutover']['first_sent_ms'] >= steps['dns-0']['done_ms'],
                        f'route.update {operation} did not move DNS before its cutover')
                grace_ms = first_final - steps['dns-0']['done_ms']
                require(grace_ms >= GRACE_MS, f'route.update {operation} wrote the lasting site {grace_ms} ms after the DNS receipt')
                result['grace_ms'] = grace_ms
            else:
                require(not any(name.startswith('dns-') for name in steps), f'route.update {operation} moved DNS for a name inside the TLD')
            result['journal'] = self.engine_receipts(summary, operation)
            if fault == 'receipt':
                dropped = steps[interrupted['step']]
                mine = [entry for entry in result['journal'] if entry['operation'] == f'{operation}:{interrupted["step"]}']
                require(dropped['sends'] >= 2 and sum(entry['record'] == 'seen' for entry in mine) >= 2,
                        f'route.update {operation} did not resend {interrupted["step"]} and repeat the stored result')
        made['domain'], made['route'] = new, int(replacement[0]['id'])
        made.setdefault('update_results', {})[to] = result
        self.record(f'{name}-{to}-route-update', result)
        self.set_host_family(True)

    def update_compare(self, engine, swamp):
        found = {label: next(result for made in self.routes_made.values() for key, result in made.get('update_results', {}).items() if key == name)
                 for label, name in (('engine', engine), ('swamp', swamp))}
        timings = {label: result['request_through_terminal_ms'] for label, result in found.items()}
        signed = found['engine']['operation']
        self.record(f'update-comparison-{engine}-{swamp}', {'request_through_terminal_ms': timings, 'swamp_minus_engine_ms': timings['swamp'] - timings['engine'],
                                          'engine_steps_ms': {step['name']: step['done_ms'] - (step['first_sent_ms'] or step['done_ms']) for step in signed['steps'] if step['done_ms']},
                                          'engine_operation': signed['id'], 'swamp_operation': found['swamp']['operation']['id'],
                                          'swamp_gateway_start_ms': found['swamp']['operation']['dispatch_timing']})

    def cleanup(self):
        if self.installed and not self.closed and self.project is not None:
            self.set_host_family(True)
        super().cleanup()
