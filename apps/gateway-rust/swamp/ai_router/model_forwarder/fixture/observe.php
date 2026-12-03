<?php

declare(strict_types=1);

use App\Actions\Operations\ExpireOperationAction;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Nodes\NodeAgentFootprint;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\AiRouter\Domain\AiRouterSecrets;
use Orbit\Extensions\AiRouter\Domain\AiRouterModelForwarder;
use Orbit\Extensions\AiRouter\Domain\AiRouterTaskGuard;
use Symfony\Component\Console\Output\BufferedOutput;

function check(bool $valid, string $label): void
{
    if (! $valid) {
        fwrite(STDERR, "model-forwarder fixture: {$label}\n");
        exit(1);
    }
}

function reportCandidateAdmission(): void
{
    $bus = app(EngineBus::class);
    $receipts = app(RustReceiptPlan::class);
    $guard = app(AiRouterTaskGuard::class);
    $router = Node::query()->findOrFail(2);
    $prior = $guard->intent($router, [], false);
    $tag = static function (string $name, bool $matches): void {
        fwrite(STDERR, 'model-forwarder fixture: diag-'.$name.($matches ? '-ok' : '-missing').PHP_EOL);
    };
    $tag('worker', app(RustEngineWorker::class)->supportsLocalPlan('ai_router.model_forwarder.r1'));
    $capabilities = [
        1 => [['tcp.connect.read'], []],
        2 => [['config.apply', 'file.private.match', 'file.read', 'http.local_bearer.read', 'systemd.unit.read', 'ufw.ensure_rule', 'ufw.rule.list'],
            ['ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'ufw.ensure_rule_placed']],
        3 => [['account.ensure', 'account.read', 'bridge.link.read', 'config.apply', 'file.create_if_absent', 'file.ensure', 'file.read',
            'http.probe', 'ipv4.address.ensure', 'ipv4.route.ensure', 'netns.ensure', 'nft.counter.read', 'nft.table.ensure',
            'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read', 'tcp.connect.read', 'tcp.listen.read', 'ufw.ensure_rule', 'veth.pair.ensure'],
            ['account.ensure_assigned', 'http.probe.expect', 'http.probe.namespace', 'http.probe.request',
                'systemd.manager.ensure_force', 'tcp.connect.read_namespace', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced']],
    ];
    foreach ($capabilities as $node => [$actions, $features]) {
        foreach ($actions as $action) {
            $tag("node-{$node}-{$action}", $bus->supportsNodePlan($node, [$action], []));
        }
        foreach ($features as $feature) {
            $tag("node-{$node}-{$feature}", $bus->supportsNodePlan($node, [], [$feature]));
        }
    }

    $tag('guard-generation', $guard->appliedDigest($router) === $guard->digest($prior));
    $read = static function (int $node, string $action, array $input) use ($receipts): array {
        return $receipts->read($node, ['answer' => [$action, $input]])['answer'] ?? [];
    };
    $secrets = app(AiRouterSecrets::class);
    $checks = [
        'guard-config' => [2, 'file.read', ['path' => AiRouterTaskGuard::Directory.'/Caddyfile'],
            ['state' => 'present', 'type' => 'file', 'sha256' => hash('sha256', $prior['caddyfile']), 'uid' => 0]],
        'guard-unit' => [2, 'systemd.unit.read', ['unit' => AiRouterTaskGuard::Unit, 'budget_ms' => 1500], ['active_state' => 'active']],
        'guard-ufw' => [2, 'ufw.rule.list', ['comment_prefix' => AiRouterTaskGuard::AllowComment.'-node-'], ['rules' => []]],
        'guard-task-slot' => [2, 'file.private.match', [
            'path' => AiRouterTaskGuard::Directory.'/task.key', 'sha256' => hash('sha256', $secrets->task()),
        ], ['matches' => true]],
        'guard-anchor-slot' => [2, 'file.private.match', [
            'path' => AiRouterTaskGuard::Directory.'/anchor.key', 'sha256' => hash('sha256', $secrets->anchor('http://10.44.0.3:8317')),
        ], ['matches' => true]],
        'agent-bridge' => [3, 'bridge.link.read', ['interface' => 'witnessbr', 'address' => '10.77.0.1'],
            ['interface' => 'witnessbr', 'address' => '10.77.0.1']],
        'agent-certificate' => [3, 'file.read', ['path' => NodeAgentFootprint::CertificatePath], ['state' => 'present', 'type' => 'file']],
        'agent-account' => [3, 'account.read', ['user' => AiRouterModelForwarder::User], ['state' => 'absent']],
        'agent-config' => [3, 'file.read', ['path' => AiRouterModelForwarder::Directory], ['state' => 'absent']],
        'agent-table-unit' => [3, 'file.read', ['path' => '/etc/systemd/system/'.AiRouterModelForwarder::TableUnit], ['state' => 'absent']],
        'agent-forwarder-unit' => [3, 'file.read', ['path' => '/etc/systemd/system/'.AiRouterModelForwarder::Unit], ['state' => 'absent']],
        'agent-listener' => [3, 'tcp.listen.read', ['address' => '10.77.0.1:8319'], ['state' => 'idle']],
    ];
    foreach ($checks as $name => [$node, $action, $input, $expect]) {
        $actual = $read($node, $action, $input);
        $tag($name, array_intersect_key($actual, $expect) == $expect);
    }
}

try {
    [, $mode, $base, $owner] = $argv;
    check(preg_match('#\A/home/orbit/task-guard-[A-Za-z0-9]{8}/legs/(stock-php|rust)\z#D', $base) === 1
        && getenv('ORBIT_HOME') === "$base/orbit" && getenv('DB_DATABASE') === "$base/gateway.sqlite"
        && in_array($owner, ['stock-php', 'rust'], true), 'disposable-store-required');
    require 'vendor/autoload.php';
    $app = require 'bootstrap/app.php';
    $app->make(Kernel::class)->bootstrap();

    if ($mode === 'seed') {
        [$type, $key] = explode(' ', trim((string) file_get_contents("$base/host.pub")));
        $pin = base64_decode($key, true);
        check($type === 'ssh-ed25519' && is_string($pin) && $pin !== '', 'host-key');
        $node = Node::withoutEvents(fn (): Node => Node::query()->create([
            'name' => 'forwarder', 'wireguard_ip' => '10.44.0.4', 'public_ssh_host' => '10.44.0.4',
            'platform' => 'linux', 'architecture' => 'x86_64', 'status' => 'active', 'user' => 'orbit',
            'ssh_host_key_type' => $type, 'ssh_host_key' => $key,
            'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', $pin, true)), '='),
        ]));
        check($node->id === 3, 'forwarder-node-id');

        exit;
    }

    if ($mode === 'executor-ready') {
        check($owner === 'rust', 'executor-owner');
        $bus = app(EngineBus::class);
        $bus->ensureNode(3);
        $deadline = hrtime(true) + 20_000_000_000;
        do {
            if ($bus->supportsNodePlan(3, ['bridge.link.read', 'netns.ensure', 'veth.pair.ensure',
                'ipv4.address.ensure', 'ipv4.route.ensure', 'nft.table.ensure', 'nft.counter.read'],
                ['http.probe.namespace', 'tcp.connect.read_namespace'])) {
                exit;
            }
            usleep(300_000);
        } while (hrtime(true) < $deadline);
        check(false, 'forwarder-capabilities');
    }

    check(in_array($mode, ['apply', 'withdraw'], true), 'scenario');
    $withdraw = $mode === 'withdraw';
    $output = new BufferedOutput;
    $started = hrtime(true);
    $status = Artisan::call('ai-router:model-forwarder', [
        'node' => 'forwarder', ...($withdraw ? ['--remove' => true] : ['--bridge' => 'witnessbr', '--address' => '10.77.0.1']),
    ], $output);
    $line = trim($output->fetch());
    check($status === 0 && preg_match('/\AOperation ([1-9][0-9]*) running\z/', $line, $match) === 1, 'ordinary-console-admission');
    $id = (int) $match[1];
    $operation = Operation::query()->findOrFail($id);
    check($operation->kind === 'ai_router.model_forwarder' && $operation->node_id === 2 && $operation->target_id === 3, 'ordinary-operation');
    if ($owner === 'rust' && ! $withdraw && ($operation->state['engine']['owner'] ?? null) !== 'rust') {
        reportCandidateAdmission();
    }
    check(($operation->state['engine']['owner'] ?? null) === ($owner === 'rust' ? 'rust' : null), 'worker-owner');
    check(data_get($operation->input, 'intent.state') === ($withdraw ? 'absent' : 'present')
        && data_get($operation->input, 'intent.forwarder.state') === ($withdraw ? 'absent' : 'present'), 'admitted-intent');
    $deadline = hrtime(true) + 240_000_000_000;
    while (! $operation->status->terminal() && hrtime(true) < $deadline) {
        if ($owner === 'stock-php') {
            app(ReconcileSwampOperations::class)->settleOne($id, app(SwampCommandStep::class), app(ExpireOperationAction::class));
        }
        usleep(650_000);
        $operation->refresh();
    }
    if ($operation->status->value === 'failed' && preg_match('/\A[a-z][a-z0-9._-]{0,80}\z/', $operation->error_code ?? '')) {
        fwrite(STDERR, 'model-forwarder fixture: '.$operation->error_code.PHP_EOL);
    }
    $terminal = Http::acceptJson()->withoutRedirecting()->timeout(10)->withOptions(['proxy' => ''])
        ->get('http://10.44.0.1:8080/api/v1/operations/'.$id);
    $result = ['origin' => 'http://10.77.0.1:8319'];
    check($terminal->ok() && $terminal->json('data.status') === 'succeeded' && $terminal->json('data.result') === $result, 'ordinary-terminal');
    check(! Operation::query()->where('lock_key', 'ai_router_guard:2')->whereIn('status', ['queued', 'running'])->exists(), 'lock-release');
    $secrets = app(AiRouterSecrets::class);
    foreach ([$secrets->task(), $secrets->anchor('http://10.44.0.3:8317')] as $value) {
        foreach ([$line, $terminal->body(), json_encode($operation->input, JSON_THROW_ON_ERROR)] as $public) {
            check(! str_contains($public, $value), 'public-redaction');
        }
    }

    $steps = DB::table('operation_engine_steps')->where('operation_id', $id)->pluck('status', 'name')->all();
    if ($owner === 'rust') {
        $requiredSteps = $withdraw
            ? ['guard-port-idle', 'withdraw-forwarder-rule', 'stop-forwarder', 'stop-table-unit', 'withdraw-table',
                'verify-forwarder-account', 'verify-forwarder-idle', 'router-ssh-after', 'guard-refused-after']
            : ['bridge-identity', 'allow-forwarder-at-guard', 'probe-relayed-http', 'verify-forward-drop', 'verify-output-reset',
                'verify-input-reset', 'remove-probe-return-route', 'remove-probe-pair', 'remove-probe-namespace'];
        foreach ($requiredSteps as $required) {
            check(($steps[$required] ?? null) === 'done', 'required-receipt-'.$required);
        }
    } else {
        check($steps === [], 'stock-workflow-owner');
    }
    echo json_encode([
        'owner' => $owner, 'status' => 'succeeded', 'result' => $result, 'run_id' => $operation->state['swamp_run_id'],
        'lock_released' => true, 'redacted' => true, 'engine_steps' => count($steps),
        'terminal_ms' => (int) ((hrtime(true) - $started) / 1e6),
    ], JSON_THROW_ON_ERROR);
} catch (Throwable $failure) {
    fwrite(STDERR, 'model-forwarder fixture: exception-line-'.$failure->getLine().PHP_EOL);
    exit(1);
}
