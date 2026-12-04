<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Jobs\Proof\CancelProofGroup;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;
use Throwable;

/**
 * The watchdog of `proof.run`, which has no Swamp run and so no other deadline. It ends a proof only when the request that admitted
 * it is gone, never because a run is slow: a proof either shows its runs, or ends with `proof.admission_interrupted`, and never sits at
 * `runs: []`. It also closes a proof whose runs have all ended.
 */
final readonly class ProofRunWatch
{
    /**
     * The longest life of a proof without runs: the two-hour admission budget plus margin. A proof whose admission missed its deadline
     * (ProofRunIntent::deadlineMissed) ends sooner, but only once the queue shows that no admission job of it is left (ProofAdmissionJobs).
     */
    public const int AdmissionSeconds = 7500;

    /** What the Operation says when the admission was lost. */
    public const string Lost = 'The Gateway stopped before it handed the runs to Swamp. No case ran; run the proof again.';

    /**
     * With runs: the job starts them one after another, and each start is answered within 120 s. A proof whose runs have all been
     * quiet for longer has no job that will start the rest.
     */
    public const int DispatchSilenceSeconds = 300;

    /** A run in a copy that ended this long ago and still has its copy gets its group's cancel again. */
    public const int CopyReleaseSeconds = 300;

    /** A run in a copy that ended this many hours ago is no longer asked to remove its copy. */
    public const int CopyGiveUpHours = 24;

    public function __construct(private OperationStore $store, private ProofRunSettlement $settlement, private ProofAdmissionJobs $jobs) {}

    /** @return int how many proofs it ended or settled */
    public function sweep(): int
    {
        $ended = 0;
        // The copies of ended runs are released on every pass, whatever the watch of the proofs does.
        try {
            $open = Operation::query()->where(fn ($query) => $query->where(fn ($query) => $query->where('kind', OperationKinds::ProofRun)
                ->whereIn('status', [OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting])
                ->where(fn ($query) => $query->where('created_at', '<', now()->subSeconds(self::AdmissionSeconds))
                    ->orWhere('state->'.ProofRunIntent::DeadlineKey, '<', now()->getTimestamp())
                    ->orWhereIn('id', ProofChildStarts::heldProofs())))
                ->orWhereIn('id', ProofChildStarts::endedHeldChildren()->select('id')))
                ->get(['id', 'kind', 'created_at', 'state', 'input->proof_operation_id as proof_id']);
            foreach ($open->where('kind', ProofGroup::OwnerKind)->pluck('proof_id')->unique() as $proofId) {
                app(ProofChildStarts::class)->resume(ValidatedData::integer($proofId));
            }
            foreach ($open->where('kind', OperationKinds::ProofRun) as $proof) {
                $children = ProofRunSettlement::children($proof->id);
                if (ProofChildStarts::needsResume($children)) {
                    app(ProofChildStarts::class)->resume($proof->id);
                    $children = ProofRunSettlement::children($proof->id);
                }
                // Reads first: a healthy proof takes the write lock for nothing on every pass.
                if (self::overdue($proof, $children) && $this->needsAction($children)) {
                    $ended += DB::transaction(fn (): int => $this->watch($proof->id));
                }
            }
        } finally {
            $this->releaseCopies();
        }

        return $ended;
    }

    /**
     * Asks again for the cancel of each group whose run in a copy ended more than CopyReleaseSeconds ago and whose copy still exists
     * with no Operation on it: the cancel that the run's end queued was lost, for example in a Gateway restart, or gave up while the
     * copy was busy. The cancel is keyed, and a group that has ended asks nothing. A run that ended more than CopyGiveUpHours ago is no
     * longer asked for: something other than a lost cancel holds its copy, and the copy shows in the Instance list for an operator.
     */
    private function releaseCopies(): void
    {
        $copies = Instance::query()->whereNotNull('task_workspace_owner_id')
            ->whereNotIn('id', Operation::query()->select('target_id')->where('target_type', 'instance')->whereNotIn('status', OperationStatus::terminalValues()));
        $runs = Operation::query()->where('kind', ProofGroup::OwnerKind)->whereIn('status', OperationStatus::terminalValues())->where('input->copy', true)
            ->whereBetween('finished_at', [now()->subHours(self::CopyGiveUpHours), now()->subSeconds(self::CopyReleaseSeconds)])
            ->whereIn('target_id', $copies->select('task_workspace_owner_id'))->pluck('id');
        foreach ($runs as $id) {
            try {
                CancelProofGroup::dispatch(ValidatedData::integer($id));
            } catch (Throwable $exception) {
                report($exception);
            }
        }
    }

    /**
     * Whether the watch may act on the proof: past the admission budget, or without runs and past the deadline of its admission.
     *
     * @param  Collection<int, Operation>  $children
     */
    private static function overdue(Operation $proof, Collection $children): bool
    {
        return $proof->created_at?->lt(now()->subSeconds(self::AdmissionSeconds)) === true
            || ($children->isEmpty() && ProofRunIntent::deadlineMissed($proof));
    }

    /** @param Collection<int, Operation> $children */
    private function needsAction(Collection $children): bool
    {
        return $children->isEmpty() || $children->every(static fn (Operation $child): bool => $child->status->terminal())
            || ($children->contains(static fn (Operation $child): bool => self::neverHandedOver($child)) && self::quiet($children));
    }

    /**
     * Whether no run of the proof moved for the dispatch silence.
     *
     * @param  Collection<int, Operation>  $children
     */
    private static function quiet(Collection $children): bool
    {
        return $children->every(static fn (Operation $child): bool => $child->updated_at !== null && $child->updated_at->lt(now()->subSeconds(self::DispatchSilenceSeconds)));
    }

    private function watch(int $id): int
    {
        $proof = Operation::query()->lockForUpdate()->find($id);
        if (! $proof instanceof Operation || $proof->status->terminal()) {
            return 0;
        }
        $children = ProofRunSettlement::children($proof->id);
        // Read again under the lock: an admission that wrote since the sweep's read keeps its proof.
        if (! self::overdue($proof, $children)) {
            return 0;
        }
        // Before the budget ends, a missed deadline is no proof of a lost job: it may wait in the queue, for example during a release
        // drain. The proof ends only when the queue its job went to holds no admission job of it; another queue, a queue that cannot
        // be read or an entry that cannot be read proves nothing, and is asked again next pass.
        // A running job keeps its reserved entry, and it writes under this lock before it is removed, so it is never missed.
        if ($proof->created_at?->lt(now()->subSeconds(self::AdmissionSeconds)) !== true && $this->jobs->held($proof) !== false) {
            return 0;
        }
        if ($children->isEmpty()) {
            $input = ValidatedData::object($proof->input);
            $this->store->change($proof, ['status' => OperationStatus::Failed, 'finished_at' => now(), 'current_step' => null, 'failed_step' => null,
                'error_code' => ProofRunSettlement::AdmissionInterrupted, 'state' => [...($proof->state ?? []), 'native_failure' => ['failed_step' => null, 'detail' => self::Lost, 'stderr_recorded' => false]],
                'result' => ['commit' => $input['commit'] ?? null, 'outcome' => 'failed', 'cases' => [], 'uncovered' => $input['uncovered'] ?? [], 'receipt_url' => null]]);

            return 1;
        }
        $unstarted = $children->filter(static fn (Operation $child): bool => self::neverHandedOver($child));
        if ($unstarted->isNotEmpty() && self::quiet($children)) {
            // No request is left to hand these runs to Swamp. End them the way an expired run ends, so the group and its VM go too.
            foreach ($unstarted as $child) {
                $this->store->change($child, ['status' => OperationStatus::Failed, 'finished_at' => now(), 'error_code' => ProofRunSettlement::AdmissionInterrupted,
                    'current_step' => null, 'lock_key' => null, 'result' => ['error_code' => ProofRunSettlement::AdmissionInterrupted]]);
                DB::afterCommit(static fn () => CancelProofGroup::dispatch($child->id));
            }
        }
        $this->settlement->settle($proof->id);

        return $proof->refresh()->status->terminal() ? 1 : 0;
    }

    /**
     * Whether Swamp never got the run: it is open, bound to no Swamp run, and not in `swamp.start_uncertain`, where Swamp may have
     * accepted the run and the reconcile pass finds it by its tag (`recoverUnbound`), which the 600 s budget covers.
     */
    private static function neverHandedOver(Operation $child): bool
    {
        return ! $child->status->terminal() && ! isset($child->state['swamp_run_id']) && $child->attempts === 0
            && $child->error_code !== 'swamp.start_uncertain' && (! isset($child->state['swamp_start']) || ProofChildStarts::held($child));
    }
}
