<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Actions\Routes\RouteMutationState;
use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineAdmission;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\EngineWait;
use App\Domain\Engine\StepSpec;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use LogicException;
use RuntimeException;

/**
 * `route:update` on the state machine (ADR 0271; docs/cli/route/engine/update.mmd): a `--domain` change of a private Route.
 * It reads the plan the Gateway admitted (`route_update.plan`, NativeRouteUpdatePlan) and runs it as host catalogue primitives
 * composed here (docs/reference/executor.md#primitives):
 *
 * - `site-<node>-account-<i>`, `-accounts`, `-read-trust`, `-trustcheck` and the same under `lasting-<node>`: route.create's
 *   checks (RouteEngineFlow::checkSteps) for each phase, before the first request: every account read and resolvable, and the
 *   trust anchor holding the plan's root or absent, so a rotation refuses before any change;
 * - `csr-<i>`, `sign-<i>`: the leaves, as route.create;
 * - `site-<node>-<part>`: route.create's site parts (RouteEngineFlow::siteParts) for the publish phase, whose Caddyfile serves the
 *   old and the new name side by side: links, pools, the phase's leaves, trust, and the Caddyfile read and applied with its
 *   live digest;
 * - `probe-<i>`: the TLS handshake with each serving Node under the new name;
 * - `dnsread-<i>-<file>`, `dnsguard-<i>`, `dnsunlink-<i>-<file>`, `dns-<i>`: route.destroy's DNS steps on each VPN Node
 *   (RouteWithdrawalSteps): both files read with `file.read`, both guards checked before either changes, a link
 *   removed, then one `config.apply` guarded by the digests the Gateway rendered from at admission ([self::dnsInput]);
 * - `cutover`: the Gateway commits the replacement authoritative and the old Route `retiring` ([self::cutover]);
 * - `grace`: the DNS grace, 31 s from the stored DNS receipts, as route.destroy's resumable wait ([EngineWait]);
 * - `final-<node>-<part>`: the same site parts for the retire phase, the lasting Caddyfile and the late leaves;
 * - `withdraw-<node>-<part>`: the old name leaves the Node ([self::withdrawParts]): the lasting Caddyfile reloaded under its own
 *   digest, the old leaf folders removed, and Caddy's admin API read back without the old name;
 * - `sibling-<node>`: another Route on that Node still answers.
 *
 * A retry of the same update is forward only and never changes engine ([self::chain]): after the cutover it runs only the
 * post-cutover steps, from the plan and receipts that the chain's cutover Operation stored. A public Route, a publication
 * change, a LAN or Ingress rule, every URL write (`APP_URL` lines and whole `.env` files), and any Node outside route.create's
 * engine gate (RouteEngineFlow::admitNodes) start on Swamp.
 */
final readonly class RouteUpdateEngineFlow implements EngineAdmission, EngineDefinition, EngineSkip, EngineWait
{
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        self::Kind => self::class,
    ];

    /** Its target stays fenced until each sent step's terminal receipt (`Engine::receiptBound`). */
    public const bool ReceiptBound = true;

    /** The success status of each fenced action this flow sends (`Engine::fencedSuccess`). */
    public const array FencedSuccess = [
        'tls.ensure_csr' => 'output',
        'file.ensure' => 'applied',
        'config.apply' => 'applied',
        'http.probe' => 'applied',
    ];

    public const string Kind = 'route.update';

    /**
     * The actions route.update sent before it composed host primitives, with the code a step bound to one ends with (Engine::retire):
     * an update bound before that release still names them in its `site-<node>`, `dns-<i>`, `final-<node>` and `withdraw-<node>`
     * steps. Each code is the one its chart step records (NativeRouteUpdateProjection::StepCodes).
     */
    public const array RetiredActions = ['route.publish_site' => 'route.publish_failed', 'dns.publish_records' => 'private_dns.publication_failed',
        'route.withdraw_site' => 'route.withdraw_failed'];

    /** The primitives beyond route.create's host family that the withdrawal sends. */
    private const array Actions = ['http.probe'];

    /** TTL 30 s and 1 s: resolvers that honor the TTL stop asking for the old name before its site leaves. */
    private const int GraceMs = RouteDestroyEngineFlow::GraceMs;

    /** Each step prefix's chart label (NativeRouteUpdateProjection::StepCodes). */
    private const array Labels = ['current' => 'Check the Route Nodes', 'csr' => 'Make a CSR on the Node', 'sign' => 'Sign the CSR', 'site' => 'Install cert, publish site',
        'lasting' => 'Install cert, publish site',
        'probe' => 'Probe the site over TLS', 'dns' => 'Move private DNS', 'dnsread' => 'Move private DNS', 'dnsguard' => 'Move private DNS', 'dnsunlink' => 'Move private DNS', 'cutover' => 'Move private DNS', 'grace' => 'Wait the DNS grace',
        'final' => 'Withdraw the old site', 'withdraw' => 'Withdraw the old site', 'sibling' => 'Withdraw the old site'];

    /**
     * When a Gateway step marked sent runs again because its worker was lost (Engine, receipt-bound runs): past the longest
     * run of any of them, a probe's three tries of 5 s each. Each is idempotent.
     */
    private const int LocalResendMs = 60_000;

    /** Steps that run after the cutover commit, also on a forward retry. */
    private const array AfterCutover = ['grace', 'final', 'withdraw', 'sibling'];

    public function __construct(private RouteEngineFlow $create, private NativeRouteUpdateProjection $projection) {}

    public function steps(Operation $operation): array
    {
        $intent = self::intent($operation);
        if (self::owner($operation) === 'swamp') {
            throw new EngineUnsupported('A retry of a Swamp-started update stays on Swamp.');
        }
        $resumed = self::cutoverOwner($operation);
        $plan = self::plan($resumed ?? $operation);
        self::shapes($intent, $plan);
        // Earlier outputs as each order's size check reads them before anything runs, as route.create sizes its own.
        $sized = static fn (string $step): string => str_contains($step, '-account-') ? RouteEngineFlow::PlannedAccount
            : (str_starts_with($step, 'sign-') ? RouteEngineFlow::PlannedOutput['sign'] : RouteEngineFlow::PlannedOutput['site']);

        // Every step waits for `current`: the Caddyfile recheck under the Node hold, outside the bind's write transaction.
        $steps = [new StepSpec('current', 0, 'route.plan_check', 'gateway', budgetMs: 60_000, resendMs: self::LocalResendMs)];
        // route.create's checks for each phase the attempt runs, before its first request: the accounts the parts write for, and the
        // trust anchor against the plan's root, so a missing account or a root rotation refuses before anything changed.
        $checks = [];
        foreach ($resumed === null ? ['publish' => 'site', 'retire' => 'lasting'] : ['retire' => 'lasting'] as $phase => $prefix) {
            $lists = ValidatedData::object($plan[$phase]);
            foreach (ValidatedData::integerList($lists['site_nodes']) as $node) {
                [$read, $checked] = RouteEngineFlow::checkSteps($lists, $node, $prefix, ['current']);
                [$steps, $checks] = [[...$steps, ...$read], [...$checks, ...$checked]];
            }
        }
        $before = ['current', ...$checks];
        if ($resumed === null) {
            $signs = [];
            foreach (array_keys(RouteExecutionProof::objects($plan['leaves'])) as $index) {
                $node = ValidatedData::integer(RouteExecutionProof::objects($plan['leaves'])[$index]['node_id']);
                $this->create->csrInput(RouteExecutionProof::objects($plan['leaves'])[$index]);
                $steps[] = new StepSpec("csr-{$index}", $node, 'tls.ensure_csr', (string) $node, $before, budgetMs: 60_000, resendMs: 15_000,
                    features: [RouteEngineFlow::CsrFeature]);
                $steps[] = new StepSpec("sign-{$index}", 0, 'certificate.sign', 'gateway', ["csr-{$index}"], budgetMs: 30_000, resendMs: self::LocalResendMs);
                $signs[] = "sign-{$index}";
            }
            $sites = [];
            foreach (ValidatedData::integerList(ValidatedData::object($plan['publish'])['site_nodes']) as $node) {
                $sites = [...$sites, ...$this->phaseSteps($plan, 'publish', 'site', $node, $signs === [] ? $before : $signs, $steps, $sized)];
            }
            foreach (array_keys(RouteExecutionProof::objects($plan['probes'])) as $index) {
                $steps[] = new StepSpec("probe-{$index}", 0, 'route.probe', 'gateway', $sites === [] ? $before : $sites, budgetMs: 60_000, resendMs: self::LocalResendMs);
                $before[] = "probe-{$index}";
            }
            foreach (RouteExecutionProof::objects($plan['dns']) as $index => $row) {
                $steps = [...$steps, ...self::dnsSteps($operation, $plan, $index, $before)];
                $before[] = "dns-{$index}";
            }
            $steps[] = new StepSpec('cutover', 0, 'route.cutover', 'gateway', $before, budgetMs: 30_000, resendMs: self::LocalResendMs);
            $before = ['cutover'];
        }
        if ($resumed !== null) {
            $before = ['current', ...$checks];
        }
        if ($plan['dns'] !== []) {
            $steps[] = new StepSpec('grace', 0, 'route.dns_grace', 'gateway', $before, budgetMs: 60_000, resendMs: self::LocalResendMs);
            $before = ['grace'];
        }
        $finals = [];
        foreach (ValidatedData::integerList(ValidatedData::object($plan['retire'])['site_nodes']) as $node) {
            $finals[$node] = $this->phaseSteps($plan, 'retire', 'final', $node, $before, $steps, $sized)[0];
        }
        $withdrawn = [];
        foreach (array_unique(array_map(static fn (array $row): int => ValidatedData::integer($row['node_id']), RouteExecutionProof::objects($plan['cleanup']))) as $node) {
            $after = isset($finals[$node]) ? [$finals[$node]] : $before;
            foreach (self::withdrawParts($plan, $node) as [$part, $action]) {
                RouteEngineFlow::fits($this->withdrawInput($operation, $plan, $node, $part, $sized));
                $steps[] = new StepSpec("withdraw-{$node}-{$part}", $node, $action, (string) $node, $after, budgetMs: $action === 'config.apply' ? 180_000 : 60_000, resendMs: 15_000);
                $after = ["withdraw-{$node}-{$part}"];
            }
            $withdrawn[$node] = $after[0];
        }
        foreach (ValidatedData::integerList($plan['retire_nodes']) as $node) {
            $after = $withdrawn[$node] ?? $finals[$node] ?? null;
            $steps[] = new StepSpec("sibling-{$node}", 0, 'route.probe', 'gateway', $after === null ? $before : [$after], budgetMs: 60_000, resendMs: self::LocalResendMs);
        }

        return $steps;
    }

    /**
     * One phase's site parts on one Node, each after the one before it, sized before anything starts; answers the last step.
     *
     * @param  array<string, mixed>  $plan
     * @param  list<string>  $after
     * @param  list<StepSpec>  $steps
     * @param  callable(string): string  $sized
     * @return list<string>
     */
    private function phaseSteps(array $plan, string $phase, string $prefix, int $node, array $after, array &$steps, callable $sized): array
    {
        $lists = ValidatedData::object($plan[$phase]);
        foreach ($this->create->siteParts($lists, $node, ValidatedData::integerList($lists['leaf_indexes'])) as [$part, $action, $features, $budget]) {
            RouteEngineFlow::fits($this->create->hostInput($lists, $node, $part, $sized, $prefix, self::checks($prefix)));
            $steps[] = new StepSpec("{$prefix}-{$node}-{$part}", $node, $action, (string) $node, $after, budgetMs: $budget, resendMs: 15_000, features: $features);
            $after = ["{$prefix}-{$node}-{$part}"];
        }

        return $after;
    }

    /** The prefix of the checks a phase's parts read their accounts from: `site` for the publication, `lasting` for the final file. */
    private static function checks(string $prefix): string
    {
        return $prefix === 'final' ? 'lasting' : $prefix;
    }

    /** An unlink step runs only when its file's read found a link (RouteHostSteps::linked). */
    public function needed(Operation $operation, string $step, EngineRun $run): bool
    {
        if (str_starts_with($step, 'dnsunlink-')) {
            return RouteWithdrawalSteps::needed(self::dnsWithdrawal(self::source($operation, $run)['operation']), $step, $run);
        }

        return ! str_contains($step, '-unlink-') || RouteHostSteps::linked($run->output(str_replace('-unlink-', '-read-', $step)));
    }

    /**
     * The engine runs an update only inside route.create's gate (RouteEngineFlow::admitNodes) over every Node it reads or writes: the
     * phases' site Nodes and leaves, the VPN Nodes, and the Nodes the old name leaves, which also take `http.probe`.
     */
    public function admit(Operation $operation): void
    {
        $plan = self::plan(self::cutoverOwner($operation) ?? $operation);
        $nodes = static fn (mixed $rows): array => array_map(static fn (array $row): int => ValidatedData::integer($row['node_id']), RouteExecutionProof::objects($rows));
        $sites = [];
        $access = false;
        foreach (['publish', 'retire'] as $phase) {
            $lists = ValidatedData::object($plan[$phase] ?? []);
            $sites = [...$sites, ...ValidatedData::integerList($lists['site_nodes'] ?? [])];
            $access = $access || ($lists['acl'] ?? []) !== [];
        }
        $this->create->admitNodes($operation, $operation->input['route_update'] ?? null, self::intent($operation)['route_id'],
            array_values(array_unique([...$sites, ...$nodes($plan['cleanup'] ?? [])])), $nodes($plan['leaves'] ?? []), $nodes($plan['dns'] ?? []), $access, self::Actions);
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        $source = self::source($operation, $run);
        $plan = self::plan($source['operation']);
        [$kind, $index, $part] = explode('-', $step, 3) + [2 => null];
        // A leaf's signature comes from the run that signed it, the chain's cutover Operation on a forward retry; reads and account
        // answers come from this run's own steps.
        $output = static fn (string $name): ?string => str_starts_with($name, 'sign-') ? $source['run']->output($name) : $run->output($name);

        return match ($kind) {
            'csr' => $this->create->csrInput(RouteExecutionProof::objects($plan['leaves'])[(int) $index]),
            'site' => $this->create->hostInput(ValidatedData::object($plan['publish']), (int) $index, (string) $part, $output, 'site'),
            'lasting' => $this->create->hostInput(ValidatedData::object($plan['retire']), (int) $index, (string) $part, $output, 'lasting'),
            'final' => $this->create->hostInput(ValidatedData::object($plan['retire']), (int) $index, (string) $part, $output, 'final', 'lasting'),
            'dnsread', 'dnsunlink', 'dns' => RouteWithdrawalSteps::input(self::dnsWithdrawal($source['operation']), $step, $run),
            'withdraw' => $this->withdrawInput($operation, $plan, (int) $index, (string) $part, $output),
            default => throw new LogicException("Step [{$step}] is a Gateway step."),
        };
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        $source = self::source($operation, $run);
        $plan = self::plan($source['operation']);
        $parts = explode('-', $step, 2);

        return match ($parts[0]) {
            'current' => self::assertCurrent($operation),
            'dnsguard' => RouteWithdrawalSteps::dnsGuard(self::dnsWithdrawal($source['operation']), (int) $parts[1], $run),
            // route.create's account and trust checks for a phase (RouteEngineFlow::checkSteps).
            'site', 'lasting' => RouteEngineFlow::check(ValidatedData::object($plan[$parts[0] === 'site' ? 'publish' : 'retire']), (int) $parts[1],
                explode('-', $parts[1], 2)[1] ?? '', $run, $parts[0]),
            'sign' => $this->create->sign($operation, RouteExecutionProof::objects($plan['leaves'])[(int) $parts[1]], $run->output("csr-{$parts[1]}") ?? '', $run),
            'probe' => $this->create->probe(RouteExecutionProof::objects($plan['probes'])[(int) $parts[1]]),
            'cutover' => $this->cutover($operation),
            'grace' => self::grace($source['run']),
            'sibling' => $this->sibling($operation, (int) $parts[1]),
            default => throw new LogicException("Step [{$step}] runs on a Node."),
        };
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        $failed = $run->failed();
        if ($failed?->name === 'current') {
            // A refused recheck sent no order and changed no Route: the Operation ends with the refusal's code, and no Route
            // projection runs, so neither Route nor any field it stores is written from this attempt's stale plan.
            app(DirectOperation::class)->project($operation, [...$run->times(), 'status' => 'failed', 'error_code' => $failed->error_code,
                'failure' => RouteEngineFlow::failure(self::Labels['current'], $failed)],
                ['error_code' => $failed->error_code, 'failed_step' => self::Labels['current']]);

            return;
        }
        if ($failed !== null && $operation->cancel_requested_at !== null && str_starts_with($failed->name, 'sign-')) {
            $failed = null;
        }
        $data = match (true) {
            $failed !== null => ['status' => 'failed', 'error_code' => $failed->error_code,
                'failure' => RouteEngineFlow::failure(self::chartStep($failed->name, self::committed($operation, $run)), $failed)],
            $run->succeeded() => ['status' => 'succeeded', 'error_code' => null],
            default => ['status' => 'cancelled', 'error_code' => 'operation.cancelled', 'result' => []],
        };
        $this->projection->apply($operation, [...$data, ...$run->times()]);
    }

    /**
     * A step's name as the chart's label for NativeRouteUpdateProjection. Once the cutover is committed every failure is a
     * post-cutover label, so the projection keeps the replacement authoritative and never demotes it.
     */
    public static function chartStep(string $name, bool $committed): string
    {
        [$kind] = explode('-', $name, 2);
        $label = self::Labels[$kind] ?? throw new LogicException("Step [{$name}] has no chart label.");

        return $committed && ! in_array($kind, self::AfterCutover, true) ? self::Labels['withdraw'] : $label;
    }

    /**
     * The earlier unsettled attempts of the same Route and replacement that this Operation retries, oldest first. The Route and
     * replacement are matched in SQL, so `$columns` decides how much of each attempt is read: the engine bind reads no input.
     *
     * @param  list<string>  $columns
     * @return list<Operation>
     */
    public static function attempts(Operation $operation, array $columns = ['*']): array
    {
        $result = self::resultRouteId($operation);
        if ($result === null || $operation->target_id === $result) {
            return [];
        }

        return array_values(Operation::query()->select($columns)->where('kind', self::Kind)->where('target_type', 'route')->where('target_id', $operation->target_id)
            ->where('id', '<', $operation->id)->where('status', '!=', OperationStatus::Succeeded->value)
            ->where('input->route_update->result_route_id', $result)->orderBy('id')->get()->all());
    }

    /** The replacement Route, from the input or, on a row read without it, from its `result_route_id` column. */
    private static function resultRouteId(Operation $operation): ?int
    {
        $result = array_key_exists('input', $operation->getAttributes())
            ? (ValidatedData::object($operation->input['route_update'] ?? [])['result_route_id'] ?? null) : $operation->getAttribute('result_route_id');

        return is_numeric($result) ? (int) $result : null;
    }

    /**
     * Which engine owns the update chain: `engine` once an attempt ran there, `swamp` once one was bound to or may have reached
     * Swamp (an uncertain start included), null before either. The owner decides every retry.
     */
    public static function owner(Operation $operation): ?string
    {
        $owners = [];
        foreach (self::attempts($operation) as $earlier) {
            if (Engine::owns($earlier)) {
                $owners['engine'] = true;
            } elseif (isset($earlier->state['swamp_run_id']) || in_array($earlier->error_code, ['swamp.start_uncertain', 'operation.timed_out'], true)) {
                // An unbound attempt that timed out may have been an uncertain start whose code the expiry replaced: Swamp may run it.
                $owners['swamp'] = true;
            }
        }
        if (count($owners) > 1) {
            throw new ResourceOperationException('route.update_engine_chain', 'This Route update ran on both engines; it needs an operator.', 409);
        }

        return array_key_first($owners);
    }

    /**
     * Refuses the start, in its bind transaction, while another open Route write on either engine writes a Node this update
     * writes (RouteWriteNodes): the serving, edge and retired Nodes and the VPN Nodes, of this plan, or after a committed cutover of the plan it resumes alone.
     */
    public static function holdNodes(Operation $operation): void
    {
        if ($operation->kind !== self::Kind) {
            return;
        }
        RouteWriteNodes::refuseEngineBeside($operation, RouteWriteNodes::written($operation));
    }

    /**
     * Refuses a removal of the replacement an open engine-run update publishes: its Operation lock names the old Route, so the
     * replacement is fenced here.
     */
    public static function assertNotFenced(Route $route): void
    {
        $open = Operation::query()->where('kind', self::Kind)->whereNotIn('status', OperationStatus::terminalValues())
            ->where('input->route_update->result_route_id', $route->id)->where('target_id', '!=', $route->id)->get()
            ->first(static fn (Operation $update): bool => Engine::owns($update));
        if ($open !== null) {
            throw new ResourceOperationException('operation.target_busy', 'An open Route update publishes this Route.', 409, details: ['operation_id' => $open->id]);
        }
    }

    /**
     * The attempt whose cutover step is done: every later attempt resumes from its stored plan, leaves and receipts.
     *
     * @param  list<string>  $columns
     */
    public static function cutoverOwner(Operation $operation, array $columns = ['*']): ?Operation
    {
        foreach (self::attempts($operation, $columns) as $earlier) {
            if (Engine::owns($earlier) && self::committedCutover($earlier)) {
                return $earlier;
            }
        }

        return null;
    }

    /**
     * Refuses a start that would mix engines or replay a stale file (StartSwampRun, before the engine decision): a Swamp start
     * of an engine-owned chain, and a resumed lasting Caddyfile that no longer equals the one rendered now, because a sibling
     * Route was published or withdrawn on that Node since the cutover. The same command run again after the sibling settles
     * renders the same file.
     */
    public static function assertChain(Operation $operation, bool $engine): void
    {
        if ($operation->kind !== self::Kind || ! is_array($operation->input['route_update'] ?? null)) {
            return;
        }
        $owner = self::owner($operation);
        if (! $engine && $owner === 'engine') {
            throw new ResourceOperationException('route.update_engine_chain', 'This Route update began on the engine; its retry runs there or not at all.', 409);
        }
    }

    /**
     * The `current` step, the first of every attempt: under the Node hold that the bind took (holdNodes), the stored Caddyfiles
     * this run would write are still current. It renders whole Caddyfiles, so it runs as a Gateway step outside any transaction,
     * not in the bind's: the hold keeps every other Route write off these Nodes from the bind on, so a check after the bind
     * commit sees what the bind saw, and no step that writes a Node starts before it passes.
     */
    public static function assertCurrent(Operation $operation): string
    {
        $resumed = self::cutoverOwner($operation);
        try {
            $resumed === null ? self::assertPlanCurrent($operation) : self::assertLastingCurrent($resumed);
        } catch (ResourceOperationException $exception) {
            throw new EngineStepRefusal($exception->errorCode, "The recheck before any write refused the update ({$exception->errorCode}).", $exception->getMessage(), $exception);
        }

        return 'current';
    }

    /**
     * Under the Node hold and before any step is sent, a first attempt's stored Caddyfiles (the side-by-side publication and
     * the lasting file) must equal what the same request captures from the catalog now. A sibling Route published or withdrawn
     * on one of its Nodes since admission makes them differ, and the start refuses before a write could drop or restore it.
     */
    private static function assertPlanCurrent(Operation $operation): void
    {
        $intent = self::intent($operation);
        $source = Route::query()->with(['targets.instance.node', 'targets.instance.project'])->findOrFail($intent['route_id']);
        $fresh = ValidatedData::object(ValidatedData::object(app(NativeRouteUpdateInput::class)->capture($source, $operation->input)['intent'] ?? [])['plan'] ?? []);
        $caddy = static fn (array $plan, string $phase): array => array_column(RouteExecutionProof::objects(ValidatedData::object($plan[$phase] ?? [])['caddy'] ?? []), 'content', 'node_id');
        $stored = self::plan($operation);
        foreach (['publish', 'retire'] as $phase) {
            if ($caddy($stored, $phase) !== $caddy($fresh, $phase)) {
                throw new ResourceOperationException('route.publication_stale', 'A Route changed on this update\'s Nodes since its admission; run the update again.', 409);
            }
        }
    }

    /**
     * Under the Node hold, a resumed update's stored lasting Caddyfile must still be what the catalog renders for that Node now:
     * after the cutover the catalog no longer serves the old name, so an unchanged retry renders the same bytes, and a sibling
     * Route published or withdrawn since then makes them differ. A stale file is refused before it can overwrite the sibling.
     */
    private static function assertLastingCurrent(Operation $resumed): void
    {
        foreach (RouteExecutionProof::objects(ValidatedData::object(self::plan($resumed)['retire'] ?? [])['caddy'] ?? []) as $row) {
            $render = app(NodeCaddyfileRenderer::class)->render(Node::query()->findOrFail(ValidatedData::integer($row['node_id'])));
            if (! $render->buildable() || $render->content !== ValidatedData::string($row['content'])) {
                throw new ResourceOperationException('route.publication_stale', 'A Route changed on this update\'s Nodes since its cutover; run the update again once it settles.', 409);
            }
        }
    }

    /**
     * The private DNS move as route.destroy's withdrawal composes it (RouteWithdrawalSteps over a DNS-only RouteWithdrawal): each
     * VPN Node's records and catalog after the move, guarded by the digests the Gateway rendered from at admission
     * (`route_update.dns_guards`, RouteFileGuards::capture). A VPN Node without captured digests starts on Swamp.
     */
    private static function dnsWithdrawal(Operation $operation): RouteWithdrawal
    {
        $rows = RouteExecutionProof::objects(self::plan($operation)['dns'] ?? []);
        $guards = ValidatedData::object($operation->input['route_update'] ?? [])['dns_guards'] ?? [];

        return new RouteWithdrawal($operation->id, [], array_map(static fn (array $row): array => ['node' => ValidatedData::integer($row['node_id']),
            'records' => ValidatedData::string($row['records']), 'catalog' => ValidatedData::string($row['catalog'])], $rows), [], [], [], [], [],
            is_array($guards) ? $guards : []);
    }

    /**
     * One VPN Node's DNS steps: the shared composition's `dnsread-<i>-…`, `dnsunlink-<i>-…` and `dns-<i>` (RouteWithdrawalSteps::steps),
     * after `$before`, with `dnsguard-<i>` between both reads and either unlink (RouteWithdrawalSteps::dnsGuard).
     *
     * @param  array<string, mixed>  $plan
     * @param  list<string>  $before
     * @return list<StepSpec>
     */
    private static function dnsSteps(Operation $operation, array $plan, int $index, array $before): array
    {
        $vpn = ValidatedData::integer(RouteExecutionProof::objects($plan['dns'])[$index]['node_id']);
        $shared = array_values(array_filter(RouteWithdrawalSteps::steps(self::dnsWithdrawal($operation), static fn (): array => []),
            static fn (StepSpec $step): bool => in_array($step->name, ["dnsread-{$index}-records", "dnsread-{$index}-catalog", "dnsunlink-{$index}-records",
                "dnsunlink-{$index}-catalog", "dns-{$index}"], true)));
        $steps = [];
        foreach ($shared as $step) {
            $after = match (true) {
                str_starts_with($step->name, 'dnsread-') => $before,
                str_starts_with($step->name, 'dnsunlink-') => ["dnsguard-{$index}"],
                default => $step->after,
            };
            $steps[] = new StepSpec($step->name, $step->node, $step->action, $step->target, $after, $step->budgetMs, $step->resendMs, $step->onFailure,
                $step->optional, $step->features, $step->success);
            if ($step->name === "dnsread-{$index}-catalog") {
                $steps[] = new StepSpec("dnsguard-{$index}", 0, 'route.guard', 'gateway', ["dnsread-{$index}-records", "dnsread-{$index}-catalog"], budgetMs: 30_000,
                    resendMs: self::LocalResendMs);
            }
        }
        // Listed in the order they run: both reads, the guard, both link removals, the write.
        $order = ["dnsread-{$index}-records", "dnsread-{$index}-catalog", "dnsguard-{$index}", "dnsunlink-{$index}-records", "dnsunlink-{$index}-catalog", "dns-{$index}"];
        usort($steps, static fn (StepSpec $a, StepSpec $b): int => array_search($a->name, $order, true) <=> array_search($b->name, $order, true));
        if (count($steps) !== 6 || $vpn !== $steps[0]->node) {
            throw new LogicException("The DNS steps of VPN Node {$vpn} are not the shared composition's.");
        }

        return $steps;
    }

    /**
     * The old name's withdrawal from one Node as `[part, action]`, in route.withdraw_site's order: the lasting Caddyfile applied under its own digest so Caddy reloads without a write, each old leaf's two
     * folders removed, and Caddy's admin API read back without the old name. A Node whose leaves leave without a lasting
     * Caddyfile, or a leaf outside the executor's shape, starts on Swamp.
     *
     * @param  array<string, mixed>  $plan
     * @return list<array{string, string}>
     */
    private static function withdrawParts(array $plan, int $node): array
    {
        $parts = [['caddy', 'config.apply']];
        foreach (array_keys(self::withdrawnLeaves($plan, $node)) as $index) {
            $parts[] = ["leaf-{$index}", 'file.ensure'];
            $parts[] = ["copy-{$index}", 'file.ensure'];
        }
        $parts[] = ['check', 'http.probe'];

        return $parts;
    }

    /**
     * One withdrawal part's primitive input on one Node.
     *
     * @param  array<string, mixed>  $plan
     * @param  callable(string): ?string  $output
     * @return array<string, mixed>
     */
    private function withdrawInput(Operation $operation, array $plan, int $node, string $part, callable $output): array
    {
        $caddy = array_values(array_filter(RouteExecutionProof::objects(ValidatedData::object($plan['retire'])['caddy'] ?? []),
            static fn (array $row): bool => ValidatedData::integer($row['node_id']) === $node));
        if ($caddy === []) {
            throw new EngineUnsupported("Node {$node} has no lasting Caddyfile to withdraw the old name over.");
        }
        $leaves = self::withdrawnLeaves($plan, $node);
        [$kind, $index] = explode('-', $part, 2) + [1 => '0'];
        // The account copies lie in the home the lasting phase's account check read (`lasting-<node>-account-0`).
        $home = static fn (): string => RouteEngineFlow::owner($output("lasting-{$node}-account-0"))[1];
        $content = ValidatedData::string(end($caddy)['content']);

        return match ($kind) {
            // The final step wrote this file: its digest is both the guard and the desired bytes, so a sibling Route that changed it
            // since refuses `owned_revision_conflict`, and Caddy reloads on every run.
            'caddy' => RouteHostSteps::caddy($content, hash('sha256', $content)),
            'leaf' => [...RouteHostSteps::absent(RouteWithdrawalSteps::Certificates.'/'.$leaves[(int) $index]), 'recursive' => true],
            'copy' => [...RouteHostSteps::absent($home().'/.orbit/certificates/'.$leaves[(int) $index]), 'recursive' => true],
            'check' => ['url' => RouteWithdrawalSteps::Admin, 'budget_ms' => RouteWithdrawalSteps::AdminBudgetMs, 'lacks' => ['"'.self::oldDomain($operation).'"']],
            default => throw new LogicException("Withdrawal step [{$part}] has no input."),
        };
    }

    /**
     * The scopes of the old leaves a Node drops, each in the Node account's and the executor's shape.
     *
     * @param  array<string, mixed>  $plan
     * @return list<string>
     */
    private static function withdrawnLeaves(array $plan, int $node): array
    {
        $account = self::account($plan, $node);
        $leaves = [];
        foreach (RouteExecutionProof::objects($plan['cleanup']) as $row) {
            $leaf = ValidatedData::object($row['leaf']);
            if (ValidatedData::integer($row['node_id']) !== $node) {
                continue;
            }
            if (ValidatedData::string($leaf['user']) !== $account || preg_match(RouteEngineFlow::Scope, ValidatedData::string($leaf['scope'])) !== 1) {
                throw new EngineUnsupported('A leaf outside the account or scope shape runs on Swamp.');
            }
            $leaves[] = ValidatedData::string($leaf['scope']);
        }

        return array_values(array_unique($leaves));
    }

    /** @param  array<string, mixed>  $plan */
    private static function account(array $plan, int $node): string
    {
        $nodes = is_array($plan['nodes'] ?? null) ? $plan['nodes'] : [];
        $account = ValidatedData::object($nodes[$node] ?? $nodes[(string) $node] ?? [])['account'] ?? null;

        return is_string($account) && preg_match(RouteEngineFlow::Name, $account) === 1 ? $account
            : throw new EngineUnsupported("Node {$node} has no account in the executor's shape.");
    }

    /** The old name, which no Node serves once the withdrawal is done. */
    private static function oldDomain(Operation $operation): string
    {
        $domain = Route::query()->findOrFail(self::intent($operation)['route_id'])->domain;

        return preg_match(RouteEngineFlow::Domain, $domain) === 1 ? $domain : throw new EngineUnsupported('A domain outside the executor\'s shape runs on Swamp.');
    }

    /**
     * The cutover commit: one transaction makes the replacement authoritative and the old Route `retiring`. The step's receipt
     * row is its acknowledgement; a rerun after a crash between the two finds the commit and answers the same output.
     */
    private function cutover(Operation $operation): string
    {
        $intent = self::intent($operation);

        return DB::transaction(function () use ($intent): string {
            $source = Route::query()->lockForUpdate()->findOrFail($intent['route_id']);
            $selected = Route::query()->lockForUpdate()->findOrFail($intent['result_route_id']);
            if ($source->status !== RouteStatus::Retiring) {
                app(RouteMutationState::class)->cutover($source, $selected);
                $source->update(['status' => RouteStatus::Retiring]);
            }
            $selected->update([...ValidatedData::object($intent['selected']), 'status' => RouteStatus::Active, 'sites_published' => true,
                'failed_step' => null, 'error_code' => null]);

            return "cutover {$source->id} to {$selected->id}";
        });
    }

    /**
     * The grace ends 31 s after the last stored DNS receipt: on a forward retry, the receipts of the chain's Operation that committed
     * the cutover, so a resend or a retry never shortens it. The engine keeps that time on the step and schedules its deadline.
     */
    public function waitUntilMs(Operation $operation, string $step, EngineRun $run): ?int
    {
        $received = self::lastDns(self::source($operation, $run)['run']);

        return $step === 'grace' && $received > 0 ? $received + self::GraceMs : null;
    }

    /** Runs once the engine found the grace over ([waitUntilMs]): it records how long after the DNS receipt that was. */
    private static function grace(EngineRun $chain): string
    {
        $received = self::lastDns($chain);
        if ($received === 0) {
            throw new RuntimeException('route.dns_grace_failed: no stored DNS receipt');
        }

        return 'waited '.(Engine::nowMs() - $received).' ms after the DNS receipt';
    }

    private static function lastDns(EngineRun $chain): int
    {
        return max(array_map(static fn (OperationEngineStep $step): int => (int) $step->done_ms,
            array_filter($chain->steps, static fn (OperationEngineStep $step): bool => str_starts_with($step->name, 'dns-') && $step->status === 'done')) ?: [0]);
    }

    /**
     * Another site the Node serves still answers after the old site left, whatever kind of Route serves it (an Instance's, a
     * proxy's or a Router's). Only a Node that serves no other site has nothing to check; a Node without an address fails.
     */
    private function sibling(Operation $operation, int $node): string
    {
        $intent = self::intent($operation);
        $own = array_values(array_filter([Route::query()->find($intent['route_id'])?->domain, Route::query()->find($intent['result_route_id'])?->domain]));
        $served = Node::query()->findOrFail($node);
        $probe = self::siblingProbe($served, array_values(app(DevelopmentSiteRepository::class)->forNode($served)->all()), $own);

        return $probe === null ? "no sibling on node {$node}" : $this->create->probe($probe);
    }

    /**
     * The probe of the first other site a Node serves, by its WireGuard address; null when it serves no other site.
     *
     * @param  list<DevelopmentSite>  $sites
     * @param  list<string>  $own  The update's old and new names.
     * @return array{address: string, domain: string}|null
     */
    public static function siblingProbe(Node $node, array $sites, array $own): ?array
    {
        $domains = array_values(array_unique(array_filter(array_map(static fn (DevelopmentSite $site): string => $site->domain, $sites),
            static fn (string $domain): bool => ! in_array($domain, $own, true) && ! str_starts_with($domain, '*.'))));
        sort($domains);
        if ($domains === []) {
            return null;
        }
        $address = app(RouteRenderContext::class)->wireguardIp($node);
        if (! is_string($address)) {
            throw new RuntimeException("route.probe_failed: node {$node->id} has no WireGuard address");
        }

        return ['address' => $address, 'domain' => $domains[0]];
    }

    /**
     * The shapes the engine runs: a domain change of a private Route with no URL write, LAN or Ingress rule.
     *
     * @param  array<string, mixed>  $intent
     * @param  array<string, mixed>  $plan
     */
    private static function shapes(array $intent, array $plan): void
    {
        if ($intent['mode'] !== 'replace_domain' || $intent['effectful'] !== true || $intent['public_activated'] !== false
            || ValidatedData::object($intent['selected'])['publication'] !== RoutePublication::Private->value
            || ValidatedData::object($intent['before'])['publication'] !== RoutePublication::Private->value) {
            throw new EngineUnsupported('Only a private Route\'s domain change runs on the engine.');
        }
        foreach (['ingress', 'ingress_ports', 'lan_absent'] as $list) {
            if (($plan[$list] ?? []) !== []) {
                throw new EngineUnsupported("route.update with {$list} runs on Swamp.");
            }
        }
        foreach (['publish', 'app_url', 'retire'] as $phase) {
            $lists = ValidatedData::object($plan[$phase]);
            // APP_URL lines and whole .env files are written by Swamp alone (operation-route-update).
            foreach (['url_lines', 'env_files', 'lan'] as $list) {
                if (($lists[$list] ?? []) !== []) {
                    throw new EngineUnsupported("route.update with {$phase} {$list} runs on Swamp.");
                }
            }
        }
    }

    /**
     * Where a step's plan and receipts live: this Operation, or on a forward retry the chain's Operation that committed the
     * cutover, whose stored plan, signed leaves and DNS receipt time the retry repeats.
     *
     * @return array{operation: Operation, run: EngineRun}
     */
    private static function source(Operation $operation, EngineRun $run): array
    {
        if (isset($run->steps['cutover'])) {
            return ['operation' => $operation, 'run' => $run];
        }
        $chain = self::cutoverOwner($operation);
        if ($chain === null) {
            return ['operation' => $operation, 'run' => $run];
        }
        $steps = OperationEngineStep::query()->where('operation_id', $chain->id)->get()->keyBy('name')->all();

        return ['operation' => $chain, 'run' => new EngineRun($chain->id, $steps, 0, null)];
    }

    private static function committedCutover(Operation $operation): bool
    {
        return OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', 'cutover')->where('status', 'done')->exists();
    }

    /** Whether this run, or the chain it resumes, committed the cutover. */
    private static function committed(Operation $operation, EngineRun $run): bool
    {
        $cutover = $run->steps['cutover'] ?? null;

        return $cutover === null || $cutover->status === 'done';
    }

    /** @return array{route_id: int, result_route_id: int, mode: string, effectful: bool, selected: mixed, before: mixed, public_activated: mixed} */
    private static function intent(Operation $operation): array
    {
        $intent = ValidatedData::object($operation->input['route_update'] ?? []);

        return ['route_id' => ValidatedData::integer($intent['route_id'] ?? 0), 'result_route_id' => ValidatedData::integer($intent['result_route_id'] ?? 0),
            'mode' => ValidatedData::string($intent['mode'] ?? ''), 'effectful' => ($intent['effectful'] ?? false) === true,
            'selected' => $intent['selected'] ?? null, 'before' => $intent['before'] ?? null, 'public_activated' => $intent['public_activated'] ?? false];
    }

    /** @return array<string, mixed> */
    public static function plan(Operation $operation): array
    {
        return ValidatedData::object(ValidatedData::object($operation->input['route_update'] ?? [])['plan'] ?? []);
    }
}
