<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineAdmission;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineEvidence;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineSkip;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\EngineUnsupported;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\StepSpec;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\RepositoryReadAccess;
use App\Domain\Instances\InstanceDestroyKind;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstancePlacement;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\GitBranchName;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\Crypt;
use LogicException;

/**
 * `task:sync` of a task copy on the engine (docs/cli/task/engine/sync.mmd): the default branch into the copy's Node mirror
 * (`instance.fetch_branch`, which makes a missing mirror from the default's), then what the copy lacks of the pinned head as one
 * bundle, composed of catalogue primitives (docs/reference/executor.md#primitives), and only `refs/remotes/origin/<default>`
 * moved by a compare-and-swap, then the scratch cleared, after a failure too. The read token is minted at routing and reaches only
 * the Node, as a blob; it is minted again only when the Gateway lost it before any order carried it.
 */
final readonly class TaskSyncEngineFlow implements EngineAdmission, EngineDefinition, EngineEvidence, EngineSkip
{
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        self::Kind => self::class,
    ];

    /** Its target stays fenced until each sent step's terminal receipt (`Engine::receiptBound`). */
    public const bool ReceiptBound = true;

    /** The success status of each fenced action this flow sends (`Engine::fencedSuccess`). */
    public const array FencedSuccess = [
        'instance.fetch_branch' => 'output',
        'file.ensure' => 'applied',
        'file.read' => 'output',
        'account.read' => 'output',
        // The git family (ADR 0271 N3) answers its JSON as output.
        'git.bundle.ensure' => 'output',
        'git.fetch' => 'output',
        'git.history.read' => 'output',
        'git.ref.ensure' => 'output',
        'git.worktree.read' => 'output',
    ];

    public const string Kind = 'tasks.sync';

    /** The executor input that seeds a missing mirror from the default's, which an older executor refuses. */
    public const string SeedFeature = 'instance.fetch_seed';

    /** The git inputs #4306 added, which an executor reports only once it takes them (docs/reference/executor.md#the-git-family). */
    public const string RefFeature = 'git.history.ref';

    public const string PathsFeature = 'git.history.common_paths';

    public const string ObjectsFeature = 'git.fetch.objects_only';

    /** `git.worktree.read` with `renames`: a staged rename counts once, as main's porcelain v1 status counted it. */
    public const string RenamesFeature = 'git.worktree.renames';

    /** `git.worktree.read` with `counts_only`: HEAD's branch, its commit, the top folder and the counts, listing no path or other branch. */
    public const string CountsFeature = 'git.worktree.counts_only';

    /** Every git call with `at` trusts the copy's own work tree (`safe.directory`), which `agent` reads but `orbit` owns. */
    public const string SafeDirectoryFeature = 'git.at_safe_directory';

    /**
     * Every git call reads a work tree whose configuration sets a key its fixed settings override, such as the `core.hooksPath` of
     * Vite+'s hooks in the copy's own workspace, instead of refusing it.
     */
    public const string OverriddenKeysFeature = 'git.at_overridden_keys';

    /** What every git step with `at` needs to read the copy's own work tree. */
    public const array GuestFeatures = [self::SafeDirectoryFeature, self::OverriddenKeysFeature];

    /** Unicode White_Space, which Rust's `str::trim` removed from main's Git answers before it compared them. */
    private const string Space = '[\x{0009}-\x{000D}\x{0020}\x{0085}\x{00A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}]';

    /** The code every failed check of the import ends with, as `instance.sync_base` answered it. */
    public const string Failed = 'instance.sync_base_failed';

    /**
     * The actions a sync sent before it composed catalogue primitives (Engine::retire): a step bound to one before that release
     * fails with the import's code, so the sync fails cleanly as `tasks.sync_failed` and the operator syncs again.
     */
    public const array RetiredActions = ['instance.sync_base' => self::Failed, 'instance.clear_base' => self::Failed];

    private const string Fetch = 'fetch';

    private const string Head = 'head';

    private const string ReadRef = 'read-ref';

    private const string Kept = 'kept';

    private const string Plan = 'plan';

    private const string ScratchAbsent = 'scratch-absent';

    private const string Scratch = 'scratch';

    private const string PinRead = 'pin-read';

    private const string Pin = 'pin';

    private const string Bundle = 'bundle';

    private const string Gid = 'gid';

    private const string GuestAbsent = 'guest-absent';

    private const string Guest = 'guest';

    private const string Push = 'push';

    private const string Import = 'import';

    private const string Imported = 'imported';

    /** The bundled import's scratch, removed before the ref moves, as main cleared it right after the bundle. */
    private const string Drop = 'drop';

    /** The approved commit's ancestry, in a read of its own: a failure answers false, as main's `merge-base --is-ancestor` did. */
    private const string Approved = 'approved';

    private const string Move = 'move';

    /** Gateway: the move's own receipt settles whether another writer moved the ref. */
    private const string Moved = 'moved';

    private const string Facts = 'facts';

    private const string KeptAfter = 'kept-after';

    private const string Base = 'base';

    private const string Paths = 'paths';

    private const string Sync = 'sync';

    private const string Clear = 'clear';

    private const string ClearAfterFailure = 'clear_after_failure';

    /** The steps that bring the head into a copy that lacks it. */
    private const array ImportSteps = [self::ScratchAbsent, self::Scratch, self::PinRead, self::Pin, self::Bundle, self::Gid, self::GuestAbsent, self::Guest,
        self::Push, self::Import];

    /** The copy's workspace, which only `agent` writes. */
    private const string Workspace = '/srv/workspace';

    /** The Node scratch and the copy's bundle folder of one copy's sync, as task-copy-base-names.yml names them. */
    private const string NodeScratch = '/var/tmp/orbit-task-base-';

    private const string GuestScratch = '/tmp/orbit-task-base-';

    /** The mirror ref that names the pinned head for one bundle. */
    private const string PinRef = 'refs/orbit/task-base-';

    /** The most changed paths the work read names; the count gives the rest. */
    private const int Names = 5;

    private const int ReadBudgetMs = 10_000;

    /** The longest ref the git family takes below `refs/` (`branch_name`), so `remotes/origin/<default>` must fit it. */
    private const int RefBytes = 255;

    /** The most revisions `common_paths` takes in `against`: the head and the published commits. */
    private const int AgainstRevisions = 5000;

    private const string Commit = '/\A[0-9a-f]{40}([0-9a-f]{24})?\z/D';

    /** How long the Gateway keeps the admitted credential: the executor journal's replay window, and an hour more. */
    private const int CredentialSeconds = ExecutorJournalLookup::RetentionMs / 1000 + 3600;

    public function __construct(private TaskSyncProjection $projection, private RepositoryReadAccess $reads) {}

    /**
     * Decided once, when routing, after every step's action and feature (StepSpec): the intent names the group's own running copy on that
     * Node with its saved runtime, the Project's repository and the default's mirror, and the Project reads with scoped App access
     * or anonymously. Then the run's one read credential is minted and kept for every resend of the Operation.
     */
    public function admit(Operation $operation): void
    {
        $intent = self::intent($operation);
        $copy = ValidatedData::object($intent['copy']);
        $runtime = ValidatedData::object($copy['runtime']);
        $instance = Instance::query()->with('runtime', 'project')->find(ValidatedData::integer($intent['instance_id']));
        $saved = $instance?->runtime;
        $source = $saved?->clone_source_instance_id === null ? null : Instance::query()->find($saved->clone_source_instance_id);
        $repository = $instance === null ? null : GitHubRepository::fromOrigin($instance->project->repositoryUrl());
        if ($instance === null || $saved === null || $instance->task_workspace_owner_id !== $operation->target_id || $instance->node_id !== $operation->node_id
            || $saved->incus_project !== $runtime['project'] || $saved->container_name !== $runtime['name']
            || $repository === null || ValidatedData::object($intent['workspace'])['repository'] !== 'https://github.com/'.$repository->owner.'/'.$repository->name.'.git'
            || $copy['source_mirror'] !== ($source instanceof Instance ? "/var/lib/orbit/instance-repositories/{$source->id}.git" : '')
            || $instance->project->source_access === ProjectSourceAccess::GhCli) {
            throw new EngineUnsupported('The sync runs on the engine only for the group\'s own copy with scoped repository access.');
        }
        // Inputs the primitives cannot carry go to Swamp whole, decided from the intent: a remote ref longer than the git family's ref,
        // or more published commits than `common_paths` compares beside the head.
        if (strlen('remotes/origin/'.ValidatedData::string(ValidatedData::object($intent['workspace'])['default_branch'])) > self::RefBytes
            || count(ValidatedData::stringList($copy['published'] ?? [])) + 1 > self::AgainstRevisions) {
            throw new EngineUnsupported('The sync\'s default branch or publish history does not fit the git primitives.');
        }
        if (! Cache::has(self::credentialKey($operation))) {
            $this->mint($operation, $instance->project->source_access);
        }
    }

    public const string RustPlan = 'tasks.sync.signed-v1';

    /** Narrow candidate selection. The stock signed flow still supports every other admitted shape. */
    public function rustScope(Operation $operation): bool
    {
        $intent = self::intent($operation);
        $instance = Instance::query()->with('runtime', 'project', 'node.roles')->find($intent['instance_id']);
        $node = $instance?->node;
        $runtime = $intent['copy']['runtime'];
        $repository = $instance === null ? null : GitHubRepository::fromOrigin($instance->project->repositoryUrl());

        return $instance !== null && $node !== null && $instance->status === InstanceState::Active
            && $instance->task_workspace_owner_id === $operation->target_id && $node->id === $operation->node_id
            && $instance->runtime?->power_state === InstanceRuntimePowerState::Running
            && $instance->runtime->node_id === $node->id
            && $instance->runtime->incus_project === InstanceHostIntent::Project
            && $instance->runtime->incus_project === $runtime['project'] && $instance->runtime->container_name === $runtime['name']
            && $instance->branch === $intent['copy']['branch']
            && $repository !== null && $intent['workspace']['repository'] === 'https://github.com/'.$repository->owner.'/'.$repository->name.'.git'
            && $instance->project->source_access === ProjectSourceAccess::GitHubApp
            && $node->status === LifecycleStatus::Active && $node->platform === 'linux'
            && is_string($node->wireguard_ip) && $node->wireguard_ip !== ''
            && $node->placementEnvironment() === 'development'
            && $node->roles->contains(fn ($role): bool => $role->role === RoleName::AppDev && $role->status === LifecycleStatus::Active);
    }

    /** PHP alone uploads credential bytes. A bound Rust worker can only name the digest. */
    public function uploadRustCredential(Operation $operation, MachineBus $bus, bool $beforeBind): bool
    {
        $credential = $beforeBind ? $this->credential($operation) : [];
        if (! $beforeBind && is_string($kept = Cache::get(self::credentialKey($operation)))) {
            $credential = ['content' => Crypt::decryptString($kept)];
        }
        if (($credential['content'] ?? '') === '') {
            return false;
        }

        $digest = $operation->refresh()->state['engine_credential']['sha256'] ?? null;
        if ($digest !== hash('sha256', $credential['content'])) {
            throw new LogicException('The admitted credential does not match the saved digest.');
        }
        $stored = $bus->putContent((int) $operation->node_id, $credential['content']);

        return ($stored['sha256'] ?? null) === $digest;
    }

    /** A due fetch may run again after the content stream has aged out. Re-upload only the same cached credential. */
    public function refreshRustCredential(Operation $operation, MachineBus $bus, int $now): void
    {
        $fetch = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', self::Fetch)->first();
        $uploaded = $operation->state['engine']['credential_uploaded_ms'] ?? null;
        if (! is_int($uploaded) || $now < $uploaded + 3_300_000 || $operation->status->terminal()
            || $fetch === null || ! in_array($fetch->status, ['pending', 'sent'], true)
            || ($fetch->status === 'sent' && ($fetch->resend_at_ms === null || $now < $fetch->resend_at_ms))
            || ($operation->cancel_requested_at !== null && $fetch->first_order_expires_ms === null)) {
            return;
        }

        $this->uploadRustCredential($operation, $bus, beforeBind: false);
    }

    /**
     * Mints the run's read credential with the access mode admission took, keeps it encrypted in the Gateway cache, and keeps its
     * digest and that mode with the Operation: the digest names the content the Node keeps once it read it, so a resend of a
     * published order can always rebuild it, also when the Gateway's cache lost the content.
     */
    private function mint(Operation $operation, ProjectSourceAccess $access): string
    {
        $token = $this->reads->for(ValidatedData::string(ValidatedData::object(ValidatedData::object($operation->input)['workspace'])['repository']), $access)->githubToken();
        $line = $token === null ? '' : 'https://x-access-token:'.$token."@github.com\n";
        Cache::put(self::credentialKey($operation), Crypt::encryptString($line), self::CredentialSeconds);
        app(OperationStore::class)->change($operation, ['state' => [...($operation->refresh()->state ?? []),
            'engine_credential' => ['sha256' => hash('sha256', $line), 'source_access' => $access->value]]]);

        return $line;
    }

    /**
     * Never two writers on one copy: an engine-eligible sync whose copy's removal was admitted first is refused, never sent to Swamp,
     * once routing admitted it and again in the bind's transaction (StartSwampRun). A removal admitted later finds the bound sync's
     * Instance lock (StartInstanceDestroyAction). Plans the engine does not cover never get here: they take the unchanged Swamp path.
     */
    /**
     * While the kind is an engine kind, a confirmed removal of the group's own copy refuses the sync before routing, so neither the
     * engine nor the Swamp fallback starts it beside the removal: the copy is `removing`, or a removal of it has not ended. An
     * intent that names no copy of the group, or an unknown one, confirms nothing and routes as before. With the kind off, nothing
     * changes (Swamp admission as it was).
     */
    public static function refuseConfirmedRemoval(Operation $operation): void
    {
        $enabled = config('orbit.engine.kinds');
        $id = ValidatedData::object($operation->input)['instance_id'] ?? null;
        if ($operation->kind !== self::Kind || ! is_array($enabled) || ! in_array(self::Kind, $enabled, true) || ! is_int($id)) {
            return;
        }
        $copy = Instance::query()->find($id);
        if ($copy === null || $copy->task_workspace_owner_id !== $operation->target_id) {
            return;
        }
        if ($copy->status === InstanceState::Removing || Operation::query()->whereIn('kind', InstanceDestroyKind::Removals)
            ->where('target_type', 'instance')->where('target_id', $copy->id)->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'The task copy is being removed.', 409);
        }
    }

    public static function assertCopyFree(Operation $operation): void
    {
        if ($operation->kind !== self::Kind) {
            return;
        }
        $instance = Instance::query()->find(ValidatedData::integer(self::intent($operation)['instance_id']));
        if ($instance === null || $instance->status === InstanceState::Removing) {
            throw new ResourceOperationException('operation.target_busy', 'The task copy is being removed.', 409);
        }
    }

    /**
     * From the pinned intent alone: a bound run never asks the Node, the records or the Project again. Every step acts on the
     * copy that admission verified and the Operation locks: the Node's mirror and scratch, or the copy's repository as `agent`
     * and its bundle folder (`at`). The import steps run only when the copy lacks the head, and the ref move only when it differs.
     */
    public function steps(Operation $operation): array
    {
        $intent = self::intent($operation);
        $node = ValidatedData::integer($operation->node_id);
        $instance = (string) ValidatedData::integer($intent['instance_id']);
        $copy = (string) $node;
        $step = static fn (string $name, string $action, string $target, array $after, array $features = [], int $budget = 60_000, bool $onFailure = false): StepSpec => new StepSpec($name, $node, $action, $target, ValidatedData::stringList($after), budgetMs: $budget, resendMs: 30_000, onFailure: $onFailure, features: ValidatedData::stringList($features));
        $local = static fn (string $name, array $after): StepSpec => new StepSpec($name, 0, 'tasks.sync', 'gateway', ValidatedData::stringList($after));

        return [
            new StepSpec(self::Fetch, $node, 'instance.fetch_branch', "{$node}:fetch-{$instance}", budgetMs: 200_000, resendMs: 60_000, features: [self::SeedFeature]),
            $local(self::Head, [self::Fetch]),
            $step(self::ReadRef, 'git.history.read', $copy, [self::Head], [self::RefFeature, ...self::GuestFeatures]),
            $step(self::Kept, 'git.worktree.read', $copy, [self::Head], [self::RenamesFeature, self::CountsFeature, ...self::GuestFeatures]),
            $local(self::Plan, [self::ReadRef, self::Kept]),
            $step(self::ScratchAbsent, 'file.ensure', $copy, [self::Plan]),
            $step(self::Scratch, 'file.ensure', $copy, [self::ScratchAbsent]),
            $step(self::PinRead, 'git.history.read', $copy, [self::Plan], [self::RefFeature]),
            $step(self::Pin, 'git.ref.ensure', $copy, [self::PinRead]),
            $step(self::Bundle, 'git.bundle.ensure', $copy, [self::Scratch, self::Pin], budget: 300_000),
            $step(self::Gid, 'account.read', $copy, [self::Plan]),
            $step(self::GuestAbsent, 'file.ensure', $copy, [self::Plan]),
            $step(self::Guest, 'file.ensure', $copy, [self::GuestAbsent]),
            $step(self::Push, 'file.ensure', $copy, [self::Bundle, self::Gid, self::Guest], budget: 300_000),
            $step(self::Import, 'git.fetch', $copy, [self::Push], [self::ObjectsFeature, ...self::GuestFeatures], 300_000),
            $local(self::Imported, [self::Import]),
            // The import's scratch goes before the ref moves, as main cleared it right after the bundle, under the import's label.
            ...self::clearing(self::Drop, [self::Imported], $step, $copy),
            $step(self::Move, 'git.ref.ensure', $copy, [self::Drop.'-guest'], self::GuestFeatures),
            $local(self::Moved, [self::Move]),
            $step(self::Facts, 'git.history.read', $copy, [self::Moved], [self::RefFeature, ...self::GuestFeatures]),
            $step(self::KeptAfter, 'git.worktree.read', $copy, [self::Moved], [self::RenamesFeature, self::CountsFeature, ...self::GuestFeatures]),
            $local(self::Base, [self::Facts]),
            new StepSpec(self::Approved, $node, 'git.history.read', $copy, [self::Base], budgetMs: 60_000, resendMs: 30_000, optional: true,
                features: self::GuestFeatures),
            $step(self::Paths, 'git.history.read', $copy, [self::Base], [self::PathsFeature, ...self::GuestFeatures]),
            $local(self::Sync, [self::Paths, self::KeptAfter, self::Approved]),
            ...self::clearing(self::Clear, [self::Sync], $step, $copy),
            // What a failed or cancelled fetch or import left goes too, as the Swamp cleanup job runs after either.
            ...self::clearing(self::ClearAfterFailure, [], $step, $copy, true),
        ];
    }

    /**
     * The scratch of one sync removed: the Node's bundle folder, the mirror's pin, a stopped mirror seed's staging and the copy's
     * bundle folder, each read back by its primitive. As main did, a mirror without `HEAD` holds no pin, so its staging and the
     * copy's folder still go; otherwise the pin is read and unpinned from the value it holds, and a read that fails stops there. A
     * failure step waits for the failure steps before it.
     *
     * @param  list<string>  $after
     * @return list<StepSpec>
     */
    private static function clearing(string $prefix, array $after, Closure $step, string $target, bool $onFailure = false): array
    {
        $name = static fn (string $name): string => "{$prefix}-{$name}";

        return [
            $step($name('scratch'), 'file.ensure', $target, $after, onFailure: $onFailure),
            $step($name('mirror'), 'file.read', $target, [$name('scratch')], onFailure: $onFailure),
            $step($name('pin-read'), 'git.history.read', $target, [$name('mirror')], [self::RefFeature], onFailure: $onFailure),
            $step($name('unpin'), 'git.ref.ensure', $target, [$name('pin-read')], onFailure: $onFailure),
            $step($name('staging'), 'file.ensure', $target, [$name('unpin')], onFailure: $onFailure),
            $step($name('guest'), 'file.ensure', $target, [$name('staging')], onFailure: $onFailure),
        ];
    }

    /** The cleanup chain a step belongs to, or null. */
    private static function chain(string $step): ?string
    {
        foreach ([self::ClearAfterFailure, self::Clear, self::Drop] as $prefix) {
            if (str_starts_with($step, $prefix.'-')) {
                return $prefix;
            }
        }

        return null;
    }

    public function needed(Operation $operation, string $step, EngineRun $run): bool
    {
        $chain = self::chain($step);
        if ((in_array($step, self::ImportSteps, true) || $chain === self::Drop) && ! self::plan($run)['bundled']) {
            return false;
        }
        if ($chain !== null && str_ends_with($step, '-pin-read')) {
            return (self::output($run, "{$chain}-mirror")['state'] ?? null) === 'present';
        }
        if ($chain !== null && str_ends_with($step, '-unpin')) {
            return ($run->steps["{$chain}-pin-read"] ?? null)?->output !== 'not needed' && self::answers($run, "{$chain}-pin-read")[0] !== null;
        }
        if ($step === self::Move) {
            return self::plan($run)['changed'];
        }
        if ($step === self::Approved) {
            return self::approvedHeld($run);
        }

        return true;
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        $intent = self::intent($operation);
        $workspace = ValidatedData::object($intent['workspace']);
        $copy = ValidatedData::object($intent['copy']);
        $runtime = ValidatedData::object($copy['runtime']);
        $instance = ValidatedData::integer($intent['instance_id']);
        $mirror = ValidatedData::string($copy['mirror']);
        $in = ['instance' => ['project' => ValidatedData::string($runtime['project']), 'name' => ValidatedData::string($runtime['name'])]];
        $agent = [...$in, 'user' => 'agent'];
        $reference = 'refs/remotes/origin/'.ValidatedData::string($workspace['default_branch']);
        $pin = self::PinRef.$instance;
        $scratch = self::NodeScratch.$instance;
        $guest = self::GuestScratch.$instance;
        $root = ['user' => 'root', 'group' => 'root', 'mode' => '0700'];
        $repository = static fn (array $queries): array => ['repository' => self::Workspace, 'at' => $agent, 'budget_ms' => self::ReadBudgetMs, 'queries' => $queries];

        $prefix = self::chain($step);
        if ($prefix !== null) {
            return match (substr($step, strlen($prefix) + 1)) {
                'scratch' => ['state' => 'absent', 'path' => $scratch, 'recursive' => true],
                // Main's `present(<mirror>/HEAD)`: only a mirror with `HEAD` can hold the pin.
                'mirror' => ['path' => $mirror.'/HEAD'],
                'pin-read' => ['repository' => $mirror, 'budget_ms' => self::ReadBudgetMs, 'queries' => [['ref' => $pin]]],
                'unpin' => ['repository' => $mirror, 'ref' => $pin, 'state' => 'absent', 'expect' => self::answers($run, "{$prefix}-pin-read")[0]],
                'staging' => ['state' => 'absent', 'path' => $mirror.'.seeding', 'recursive' => true],
                'guest' => ['at' => $in, 'state' => 'absent', 'path' => $guest, 'recursive' => true],
                default => throw new LogicException("Unknown sync step [{$step}]."),
            };
        }
        $plan = static fn (): array => self::plan($run);
        $head = $step === self::Fetch ? null : self::head($run);

        return match ($step) {
            self::Fetch => ['mirror' => $mirror, 'repository' => ValidatedData::string($workspace['repository']),
                'branch' => ValidatedData::string($workspace['default_branch']), 'protocol' => 'https',
                'credential' => ['blob' => $this->credential($operation)], 'seed' => ValidatedData::string($copy['source_mirror'])],
            self::ReadRef => $repository([['ref' => $reference], ['holds' => [$head]]]),
            // Counts only: no path, stash label or other branch is decoded, so none refuses the read that main's Git calls took.
            self::Kept, self::KeptAfter => ['worktree' => self::Workspace, 'at' => $agent, 'budget_ms' => self::ReadBudgetMs, 'renames' => true, 'counts_only' => true],
            self::ScratchAbsent => ['state' => 'absent', 'path' => $scratch, 'recursive' => true],
            self::Scratch => ['state' => 'directory', 'path' => $scratch, 'owner' => $root],
            self::PinRead => ['repository' => $mirror, 'budget_ms' => self::ReadBudgetMs, 'queries' => [['ref' => $pin]]],
            // The pin names the head for this bundle; the mirror's own branch may move under a later fetch.
            self::Pin => ['repository' => $mirror, 'ref' => $pin, 'state' => 'present', 'commit' => $head, 'expect' => self::answers($run, self::PinRead)[0]],
            // Without the copy's commits the mirror also holds: the bundle drops the ones it lacks.
            self::Bundle => ['repository' => $mirror, 'ref' => $pin, 'exclude' => array_values(array_unique(array_filter([$plan()['origin'], $plan()['branch_commit']]))),
                'path' => $scratch.'/base.bundle', 'mode' => '0600'],
            self::Gid => ['user' => 'agent', 'at' => $in],
            self::GuestAbsent => ['at' => $in, 'state' => 'absent', 'path' => $guest, 'recursive' => true],
            // Root owns the copy's bundle folder; agent only reads the bundle.
            self::Guest => ['at' => $in, 'state' => 'directory', 'path' => $guest, 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0755']],
            self::Push => ['at' => $in, 'state' => 'file', 'path' => $guest.'/base.bundle', 'content' => ['node_file' => $scratch.'/base.bundle'],
                'source_sha256' => ValidatedData::string(self::output($run, self::Bundle)['sha256'] ?? null),
                'owner' => ['uid' => 0, 'gid' => ValidatedData::integer(self::output($run, self::Gid)['gid'] ?? null), 'mode' => '0640']],
            // Objects only: no ref moves but the one compare-and-swap below.
            self::Import => ['repository' => self::Workspace, 'at' => $agent, 'ref' => $pin, 'source' => ['bundle' => ['path' => $guest.'/base.bundle']]],
            // The compare-and-swap on the literal ref, from the value read before: null requires the ref to be absent.
            self::Move => ['repository' => self::Workspace, 'at' => $agent, 'ref' => $reference, 'state' => 'present', 'commit' => $head, 'expect' => $plan()['origin']],
            self::Facts => $repository([['ref' => $reference], ['holds' => [ValidatedData::string($copy['start'])]],
                ['count' => ['from' => $plan()['branch_commit'], 'to' => $head]], ['merge_base' => [$plan()['branch_commit'], $head]],
                ...(($copy['approved'] ?? '') === '' ? [] : [['holds' => [ValidatedData::string($copy['approved'])]]])]),
            self::Approved => $repository([['is_ancestor' => [ValidatedData::string($copy['approved']), $plan()['branch_commit']]]]),
            // The publish history rides in a blob, so no history outgrows the 4 KB order.
            self::Paths => $repository([['common_paths' => ['to' => $plan()['branch_commit'], 'base' => ValidatedData::string(self::answers($run, self::Facts)[3]),
                'against' => ['blob' => ['content' => json_encode([$head, ...ValidatedData::stringList($copy['published'] ?? [])], JSON_THROW_ON_ERROR)]], 'names' => self::Names]]]),
            default => throw new LogicException("Unknown sync step [{$step}]."),
        };
    }

    /**
     * The Gateway's checks between the reads (sync.rs on main): the origin's head, the copy's branch and its reads before the import,
     * that the import brought the head and the ref holds it, and at the end the base evidence of this sync, which the projection
     * records. A failed check names the import's code, so the projection names the same failure as before.
     */
    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        $intent = self::intent($operation);
        $workspace = ValidatedData::object($intent['workspace']);
        $copy = ValidatedData::object($intent['copy']);

        return match ($step) {
            self::Head => json_encode(['commit' => self::head($run)], JSON_THROW_ON_ERROR),
            self::Plan => json_encode(self::planned($run, ValidatedData::string($workspace['branch'])), JSON_THROW_ON_ERROR),
            self::Imported => self::imported($run),
            self::Moved => self::moved($run),
            self::Base => self::based($run),
            self::Sync => json_encode(self::evidenceOf($operation, $run, $workspace, $copy), JSON_THROW_ON_ERROR),
            default => throw new LogicException("Unknown sync step [{$step}]."),
        };
    }

    /**
     * The code a failed step ends the sync with: the compare-and-swap's conflict is the base ref mismatch, as the import's own
     * update-ref answered it; every other failure keeps its own code, which the projection reads as the sync's failure.
     */
    public static function errorCode(string $step, ?string $code): ?string
    {
        return $step === self::Move && $code === 'git.ref_conflict' ? 'tasks.base_ref_mismatch' : $code;
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        Cache::forget(self::credentialKey($operation));
        $this->projection->applyEngine($operation, $run);
    }

    /** The output each Node step answers, as its primitive's contract names it. */
    public function evidence(Operation $operation, string $step, string $output): bool
    {
        $value = json_decode($output, true);
        $action = collect($this->steps($operation))->firstWhere('name', $step)?->action;

        return match ($action) {
            'instance.fetch_branch' => is_array($value) && array_keys($value) === ['commit'] && ($value['commit'] === null || self::commit($value['commit'])),
            'file.ensure' => is_int($value) && $value >= 0,
            'git.history.read' => is_array($value) && is_array($value['answers'] ?? null) && array_is_list($value['answers']),
            // A counted read: HEAD, its branch and existence, the top folder and three counts.
            'git.worktree.read' => is_array($value) && (($value['state'] ?? null) === 'absent' || (($value['state'] ?? null) === 'present'
                && array_key_exists('head', $value) && array_key_exists('branch', $value) && is_bool($value['branch_exists'] ?? null) && is_string($value['toplevel'] ?? null)
                && is_int($value['modified'] ?? null) && is_int($value['untracked'] ?? null) && is_int($value['stashes'] ?? null))),
            // An unpin answers the ref absent; a pin or the move answers the commit it holds.
            'git.ref.ensure' => is_array($value) && array_key_exists('commit', $value) && is_int($value['changes'] ?? null)
                && (str_ends_with($step, '-unpin') ? $value['commit'] === null : self::commit($value['commit'])),
            'git.fetch' => is_array($value) && array_key_exists('commit', $value) && is_int($value['changes'] ?? null),
            'git.bundle.ensure' => is_array($value) && is_string($value['sha256'] ?? null),
            'account.read' => is_array($value) && is_string($value['state'] ?? null),
            'file.read' => is_array($value) && in_array($value['state'] ?? null, ['absent', 'present'], true),
            default => false,
        };
    }

    /** The Swamp step a failed engine step stands for, so a failure names the step the Swamp run would. */
    public static function label(string $step): string
    {
        return in_array(self::chain($step), [self::Clear, self::ClearAfterFailure], true) || in_array($step, [self::Clear, self::ClearAfterFailure], true)
            ? 'Discard the base scratch' : 'Bring in the base';
    }

    /** The fetch receipt's mirror head; an origin without the default branch refuses, as the import did. */
    private static function head(EngineRun $run): string
    {
        $output = json_decode((string) $run->output(self::Fetch), true, flags: JSON_THROW_ON_ERROR);
        if (! is_array($output) || ! array_key_exists('commit', $output) || ($output['commit'] !== null && ! is_string($output['commit']))) {
            throw new LogicException('The fetch answered no mirror head.');
        }

        return $output['commit'] ?? throw new EngineStepRefusal('tasks.default_branch_missing', 'the origin has no default branch');
    }

    /** @return array<string, mixed> */
    private static function output(EngineRun $run, string $step): array
    {
        $value = json_decode((string) $run->output($step), true);

        return is_array($value) ? $value : [];
    }

    /** @return list<mixed> */
    private static function answers(EngineRun $run, string $step): array
    {
        $answers = self::output($run, $step)['answers'] ?? null;

        return is_array($answers) && array_is_list($answers) ? $answers : throw new LogicException("The read [{$step}] answered nothing.");
    }

    /** `$detail` is a fixed phrase; `$message` may name what the copy holds, and stays out of the recorded detail. */
    private static function failed(string $detail, ?string $message = null): EngineStepRefusal
    {
        return new EngineStepRefusal(self::Failed, $detail, $message);
    }

    /**
     * What the copy holds before the import, as main's `kept` read it: the top folder and HEAD's short branch name, each trimmed
     * as Rust's `str::trim` did, the commit HEAD names, the origin ref's value or null for an absent ref, whether the copy lacks the
     * head (`bundled`) and whether the ref must move (`changed`). A tag named like the branch makes the short name `heads/<branch>`.
     *
     * @return array{origin: ?string, branch_commit: string, branch: string, branch_exists: mixed, bundled: bool, changed: bool}
     */
    private static function planned(EngineRun $run, string $branch): array
    {
        $head = self::head($run);
        $kept = self::output($run, self::Kept);
        if (($kept['state'] ?? null) !== 'present' || self::trimmed($kept['toplevel'] ?? null) !== self::Workspace) {
            throw self::failed('the workspace is not the copy\'s');
        }
        $now = self::trimmed($kept['branch'] ?? null);
        if ($now !== $branch) {
            throw self::failed('the workspace holds another branch', "the workspace holds {$now}");
        }
        if (! self::commit($kept['head'] ?? null)) {
            throw self::failed('git rev-parse: HEAD names no commit');
        }
        [$origin, $held] = self::answers($run, self::ReadRef);

        return ['origin' => is_string($origin) ? $origin : null, 'branch_commit' => ValidatedData::string($kept['head']), 'branch' => $branch,
            'branch_exists' => $kept['branch_exists'] ?? null, 'bundled' => $origin !== $head && $held === [], 'changed' => $origin !== $head];
    }

    /** A Git answer as main compared it: Unicode white space trimmed from both ends; a detached HEAD is the empty name. */
    private static function trimmed(mixed $value): string
    {
        return is_string($value) ? (string) preg_replace('/\A'.self::Space.'+|'.self::Space.'+\z/u', '', $value) : '';
    }

    /** @return array{origin: ?string, branch_commit: string, branch: string, branch_exists: mixed, bundled: bool, changed: bool} */
    private static function plan(EngineRun $run): array
    {
        $plan = self::output($run, self::Plan);

        return ['origin' => is_string($plan['origin'] ?? null) ? $plan['origin'] : null, 'branch_commit' => ValidatedData::string($plan['branch_commit'] ?? null),
            'branch' => ValidatedData::string($plan['branch'] ?? null), 'branch_exists' => $plan['branch_exists'] ?? null,
            'bundled' => ($plan['bundled'] ?? null) === true, 'changed' => ($plan['changed'] ?? null) === true];
    }

    /** The import brought the pinned head into the copy, or it was not needed. */
    private static function imported(EngineRun $run): string
    {
        if (self::plan($run)['bundled'] && (self::output($run, self::Import)['commit'] ?? null) !== self::head($run)) {
            throw self::failed('fetch: the bundle does not hold the head');
        }

        return 'imported';
    }

    /**
     * After the ref moved: the ref holds the head, the start is held and the branch has a merge base with the head. A move that
     * changed nothing although the ref held another value found it moved by another writer: the base ref mismatch.
     */
    private static function based(EngineRun $run): string
    {
        $head = self::head($run);
        $answers = self::answers($run, self::Facts);
        // As main's `rev-parse --verify`: a ref that names nothing fails the import, another value is the mismatch.
        if ($answers[0] === null) {
            throw self::failed('git rev-parse: the remote ref is gone');
        }
        if ($answers[0] !== $head) {
            throw new EngineStepRefusal('tasks.base_ref_mismatch', 'the remote ref does not hold the head');
        }
        if ($answers[1] === []) {
            throw self::failed('git cat-file: the copy lacks its start');
        }
        if (! is_string($answers[3])) {
            throw self::failed('git merge-base: no merge base');
        }

        return 'based';
    }

    /**
     * The move's own receipt settles it: 0 changes on its first send although the ref held another value at the read means another
     * writer put the head there. A resend that finds the ref at the head found this move's own write, whose `done` was lost.
     */
    private static function moved(EngineRun $run): string
    {
        $plan = self::plan($run);
        $move = $run->steps[self::Move] ?? null;
        if ($move !== null && $plan['changed'] && $move->output !== 'not needed' && (self::output($run, self::Move)['changes'] ?? null) === 0 && $move->sends <= 1) {
            throw new EngineStepRefusal('tasks.base_ref_mismatch', 'update-ref: another writer moved the remote ref');
        }

        return 'moved';
    }

    /** Whether the approved commit is held, from the facts read; only then is its ancestry asked, and any other answer is false. */
    private static function approvedHeld(EngineRun $run): bool
    {
        $answers = self::answers($run, self::Facts);

        return isset($answers[4]) && $answers[4] !== [];
    }

    /**
     * The base evidence of this sync, exactly as `instance.sync_base` answered it on main: the head the fetch receipt pinned, the
     * admitted branches and start, and the whole work read on that head (TaskWork).
     *
     * @param  array<string, mixed>  $workspace
     * @param  array<string, mixed>  $copy
     * @return array<string, mixed>
     */
    private static function evidenceOf(Operation $operation, EngineRun $run, array $workspace, array $copy): array
    {
        $head = self::head($run);
        $plan = self::plan($run);
        $after = self::output($run, self::KeptAfter);
        // HEAD's branch, its commit and the branch's existence as before. No counted read lists the other local branches, and no
        // output depends on them: an accepted limit (docs/reference/gateway-engine.md#taskssync).
        if (($after['state'] ?? null) !== 'present' || self::trimmed($after['branch'] ?? null) !== $plan['branch'] || ($after['head'] ?? null) !== $plan['branch_commit']
            || ($after['branch_exists'] ?? null) !== $plan['branch_exists']) {
            throw self::failed('HEAD or a local branch moved during the import');
        }
        $facts = self::answers($run, self::Facts);
        $paths = self::answers($run, self::Paths);
        $common = ValidatedData::object($paths[0]);
        // Any answer but true from the ancestry read, a failure included, is false (N3).
        $approvedStep = $run->steps[self::Approved] ?? null;
        $approved = ($copy['approved'] ?? '') === '' ? null
            : (self::approvedHeld($run) && $approvedStep?->status === 'done' && self::answers($run, self::Approved) === [true]);
        $work = ['head' => $plan['branch_commit'], 'default_commit' => $head, 'empty' => $common['base_count'] === 0,
            'paths' => ['count' => $common['count'], 'names' => $common['names']], 'uncommitted' => ValidatedData::integer($after['modified'] ?? null),
            'untracked' => ValidatedData::integer($after['untracked'] ?? null), 'stashes' => ValidatedData::integer($after['stashes'] ?? null),
            'approved_held' => $approved];
        $dirty = $work['paths']['count'] > 0 || $work['uncommitted'] > 0 || $work['untracked'] > 0 || $work['stashes'] > 0;
        $evidence = ['default_branch' => $workspace['default_branch'], 'default_commit' => $head, 'branch' => $workspace['branch'],
            'branch_commit' => $plan['branch_commit'], 'behind_by' => $facts[2], 'start' => $copy['start'], 'bundled' => $plan['bundled'],
            'changed' => $plan['changed'], 'work' => ['state' => $dirty ? 'dirty' : 'clean', ...$work]];
        if (! self::baseEvidence($operation, $evidence)) {
            throw new LogicException('The reads answered no base evidence.');
        }

        return $evidence;
    }

    /** @param array<array-key, mixed> $value */
    private static function baseEvidence(Operation $operation, array $value): bool
    {
        $intent = self::intent($operation);
        $workspace = ValidatedData::object($intent['workspace']);
        $copy = ValidatedData::object($intent['copy']);
        $output = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', self::Fetch)->value('output');
        $fetched = is_string($output) ? json_decode($output, true) : null;
        $head = is_array($fetched) ? ($fetched['commit'] ?? null) : null;
        $work = $value['work'] ?? null;
        $paths = is_array($work) ? ($work['paths'] ?? null) : null;
        $count = static fn (mixed $value): bool => is_int($value) && $value >= 0;
        $names = is_array($paths) ? ($paths['names'] ?? null) : null;

        return self::commit($head) && ($value['default_commit'] ?? null) === $head && ($value['default_branch'] ?? null) === $workspace['default_branch']
            && ($value['branch'] ?? null) === $workspace['branch'] && ($value['start'] ?? null) === $copy['start']
            && self::commit($value['branch_commit'] ?? null) && $count($value['behind_by'] ?? null) && is_bool($value['bundled'] ?? null) && is_bool($value['changed'] ?? null)
            && is_array($work) && in_array($work['state'] ?? null, ['clean', 'dirty'], true) && ($work['head'] ?? null) === $value['branch_commit']
            && ($work['default_commit'] ?? null) === $head && is_bool($work['empty'] ?? null)
            && is_array($paths) && $count($paths['count'] ?? null) && is_array($names) && array_is_list($names) && count($names) <= 5
            && count($names) <= $paths['count'] && array_all($names, static fn (mixed $name): bool => is_string($name))
            && $count($work['uncommitted'] ?? null) && $count($work['untracked'] ?? null) && $count($work['stashes'] ?? null)
            && array_key_exists('approved_held', $work) && (($copy['approved'] ?? '') === '' ? $work['approved_held'] === null : is_bool($work['approved_held']));
    }

    private static function commit(mixed $value): bool
    {
        return is_string($value) && preg_match(self::Commit, $value) === 1;
    }

    /**
     * The read credential of this Operation, as one credential-store line; empty for a public repository read without one. Once a
     * `fetch` order was published, every send names that one credential: from the Gateway cache, or by the digest the Operation
     * kept, and none mints again. Before the first publication no Node holds it, so a credential the cache lost is minted once
     * more with the admitted access mode and uploaded with that first order.
     */
    /** @return array{content: string}|array{sha256: string} */
    private function credential(Operation $operation): array
    {
        $kept = Cache::get(self::credentialKey($operation));
        if (is_string($kept)) {
            return ['content' => Crypt::decryptString($kept)];
        }
        $admitted = ValidatedData::object($operation->state['engine_credential'] ?? null);
        $published = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', self::Fetch)->whereNotNull('first_order_expires_ms')->exists();
        if (! $published) {
            // No order carried it yet, so no Node holds it: the run mints its credential again, with the mode admission took, and
            // uploads it with this first publication.
            $access = ProjectSourceAccess::tryFrom(ValidatedData::string($admitted['source_access'] ?? ''))
                ?? throw new LogicException('The admitted credential mode of this sync is gone.');

            return ['content' => $this->mint($operation, $access)];
        }
        $reference = $admitted['sha256'] ?? null;

        return is_string($reference) && preg_match('/\A[0-9a-f]{64}\z/D', $reference) === 1
            ? ['sha256' => $reference] : throw new LogicException('The admitted credential of this sync is gone.');
    }

    private static function credentialKey(Operation $operation): string
    {
        return 'tasks.sync.credential.'.$operation->id;
    }

    /**
     * The admitted intent of a task copy whose copy, runtime and inputs this flow covers, from the intent alone. A group without a
     * copy never gets here (`tasks.no_workspace` at admission); any other shape runs wholly on Swamp.
     *
     * @return array<string, mixed>
     */
    private static function intent(Operation $operation): array
    {
        $intent = ValidatedData::object($operation->input);
        $copy = $intent['copy'] ?? null;
        $workspace = $intent['workspace'] ?? null;
        $id = $intent['instance_id'] ?? null;
        $runtime = is_array($copy) ? ($copy['runtime'] ?? null) : null;
        // The executor resolves an Instance target only as `instance-<id>` in the Instance or nested-fleet Incus project (power
        // crate `incus`); any other saved runtime runs on Swamp, as an order would find no target.
        $commit = static fn (mixed $value): bool => is_string($value) && preg_match(self::Commit, $value) === 1;
        if ($operation->kind !== self::Kind || $operation->target_type !== OperationKinds::TaskGroupTarget || ! is_array($copy) || ! is_array($workspace)
            || ! is_int($id) || $id < 1 || ($intent['node_id'] ?? null) !== $operation->node_id || ($intent['group_id'] ?? null) !== $operation->target_id
            || ! is_array($runtime) || count($runtime) !== 2 || ! in_array($runtime['project'] ?? null, [InstanceHostIntent::Project, InstancePlacement::NestedProject], true)
            || ($runtime['name'] ?? null) !== 'instance-'.$id
            || ($copy['mirror'] ?? null) !== "/var/lib/orbit/instance-repositories/{$id}.git"
            || ! is_string($copy['source_mirror'] ?? null) || preg_match('#\A(/var/lib/orbit/instance-repositories/[1-9][0-9]*\.git)?\z#D', $copy['source_mirror']) !== 1
            || $copy['source_mirror'] === $copy['mirror'] || ! $commit($copy['start'] ?? null)
            || ! is_array($copy['published'] ?? []) || ! array_is_list($copy['published'] ?? []) || ! array_all($copy['published'] ?? [], $commit)
            || ! (($copy['approved'] ?? '') === '' || $commit($copy['approved']))
            || ! is_string($workspace['repository'] ?? null) || preg_match('#\Ahttps://github\.com/[^\s/]+/[^\s/]+\.git\z#D', $workspace['repository']) !== 1
            || ! is_string($workspace['default_branch'] ?? null) || ! GitBranchName::isValid($workspace['default_branch']) || ! self::executorBranch($workspace['default_branch'])
            || ($workspace['branch'] ?? null) !== 'task-'.$operation->target_id || ($copy['branch'] ?? null) !== $workspace['branch']) {
            throw new EngineUnsupported('Only a task copy\'s sync runs on the engine.');
        }

        return $intent;
    }

    /**
     * A branch name the executor accepts as well (instance crate `branch_name`): it cannot read as an option, leave `refs/heads`, or
     * end in a lock file name in any case.
     */
    private static function executorBranch(string $branch): bool
    {
        $last = basename($branch);
        $dot = strrpos($last, '.');

        return preg_match('/\A[^\-\/.]/', $branch) === 1 && preg_match('/[\/.]\z/', $branch) !== 1
            && ($dot === false || $dot === 0 || strtolower(substr($last, $dot + 1)) !== 'lock')
            && ! str_contains($branch, '..') && ! str_contains($branch, '//') && ! str_contains($branch, '@{')
            && preg_match('/[\x00-\x20\x7f~^:?*\[\\\\]/', $branch) !== 1;
    }
}
