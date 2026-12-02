<?php

declare(strict_types=1);

use App\Domain\Operations\OperationKinds;
use App\Infrastructure\Engine\EngineBus;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Domain\ConnAttachedThreads;
use Orbit\Extensions\Conn\Domain\ConnLaunchSettlement;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnLaunchIntent;
use Orbit\Extensions\Conn\Models\ConnProfile;
use Orbit\Extensions\Conn\Models\ConnThread;

function observeLaunch(string $gateway, string $owner, string $case): array
{
    $lostReply = $case === 'lost-reply';
    $environment = ConnEnvironment::query()->sole();
    $profile = ConnProfile::query()->create(['name' => 'Launch proof', 'settings' => [], 'settings_version' => 1]);
    $profile->bindings()->create(['node_id' => 1]);
    $key = (string) Str::uuid();
    $threadId = (string) Str::uuid();
    $messageId = (string) Str::uuid();
    $prompt = "  Disposable launch parity message — π\n\n";
    $request = [
        'expected_profile_id' => $profile->id,
        'expected_node_id' => 1,
        'project_id' => $environment->instance->project_id,
        'target' => ['kind' => 'existing', 'instance_id' => $environment->instance_id],
        'prompt' => $prompt,
        'model_selection' => ['instanceId' => 'codex', 'model' => 'gpt-6-astra'],
        'source' => 'web',
        'command_id' => (string) Str::uuid(),
        'thread_id' => $threadId,
        'message_id' => $messageId,
    ];
    $http = Http::asJson()->acceptJson()->withoutRedirecting()->connectTimeout(2)->timeout(10);
    $collection = "$gateway/api/v1/conn/launches";
    $start = static fn () => (clone $http)->withHeader('Idempotency-Key', $key)->post($collection, $request);
    $admission = $start();
    check($admission->status() === 202, 'launch-admission-'.$admission->status().'-'.($admission->json('error.code') ?? 'unknown'));
    $id = (int) $admission->json('data.id');

    for ($attempt = 0; $attempt < 400; $attempt++) {
        app(ConnLaunchSettlement::class)->sweep();
        $show = $http->get("$collection/$id");
        check($show->ok(), 'launch-show-'.$show->status());
        $record = $show->json('data');
        check(! str_contains($show->body(), 'Disposable launch parity message'), 'launch-prompt-disclosed');
        if ($case === 'missing-project' && $record['phase'] === 'needs_retry') {
            $child = Operation::query()->where('kind', OperationKinds::ConnLaunchInspect)
                ->where('input->launch_operation_id', $id)->sole();
            check($child->status->value === 'failed' && $child->error_code === 'conn.launch_workspace_failed'
                && ($child->state['conn_launch_owner'] ?? null) === $id, 'launch-missing-project-inspect');
            check(! Operation::query()->where('kind', OperationKinds::ConnLaunchDispatch)
                ->where('input->launch_operation_id', $id)->exists(), 'launch-missing-project-dispatch');
            check($owner === 'rust' ? ($child->state['engine']['receipt_outcome']['status'] ?? null) === 'failed'
                : Str::isUuid($child->state['swamp_run_id'] ?? null), 'launch-missing-project-owner');
            return ['owner' => $owner, 'parent_id' => $id,
                'children' => [OperationKinds::ConnLaunchInspect => ['id' => $child->id, 'run_id' => $child->state['swamp_run_id']]],
                'launch' => ['phase' => $record['phase'], 'inspect_error' => $child->error_code, 'dispatched' => false]];
        }
        check($record['phase'] !== 'needs_retry', 'launch-retry-'.($record['error_code'] ?? 'unknown'));
        if ($record['phase'] === 'ready') {
            break;
        }
        usleep(250_000);
    }
    check($record['phase'] === 'ready' && $record['status'] === 'succeeded', 'launch-not-ready');
    check($record['thread']['environment_id'] === $environment->environment_id
        && $record['thread']['thread_id'] === $threadId && $record['thread']['message_id'] === $messageId, 'launch-receipt-identities');

    $replay = $start();
    check($replay->status() === 202 && (int) $replay->json('data.id') === $id && $replay->json('data.phase') === 'ready',
        'launch-idempotency-'.$replay->status().'-'.($replay->json('error.code') ?? ($replay->json('data.phase') ?? 'unknown')));
    check(Operation::query()->where('kind', OperationKinds::ConnLaunch)->count() === 1, 'launch-parent-count');
    $launch = Operation::query()->findOrFail($id);
    check(! ConnLaunchIntent::query()->whereKey($id)->exists(), 'launch-private-intent-leftover');
    check(ConnAttachedThreads::entries($profile->refresh()->settings['attachedThreads'] ?? null) === [
        ['environmentId' => $environment->environment_id, 'threadId' => $threadId],
    ], 'launch-profile-publication');
    check(ConnThread::forEnvironment($environment)->where('thread_id', $threadId)->count() === 1, 'launch-thread-publication');

    $projection = $http->withToken($environment->admin_session)->withHeader('x-t3-orchestration-protocol', '2')
        ->get($environment->url.'/api/orchestration/threads/'.$threadId);
    check($projection->ok(), 'guest-launch-readback-'.$projection->status());
    $snapshot = $projection->json('projection');
    check(is_array($snapshot) && isset($snapshot['messages']), 'guest-launch-readback-shape');
    $messages = array_filter($snapshot['messages'], static fn (array $message): bool => ($message['role'] ?? null) === 'user');
    $message = reset($messages);
    check(count($messages) === 1 && ($message['id'] ?? null) === $messageId && ($message['threadId'] ?? null) === $threadId
        && ($message['text'] ?? null) === $prompt && Carbon::parse($message['createdAt'])->equalTo(Carbon::parse($record['thread']['accepted_at'])),
        'guest-launch-message');

    $children = [];
    foreach ([OperationKinds::ConnLaunchInspect, OperationKinds::ConnLaunchDispatch] as $kind) {
        $attempts = Operation::query()->where('kind', $kind)->where('input->launch_operation_id', $id)->orderBy('id')->get();
        $recovered = $lostReply && $kind === OperationKinds::ConnLaunchDispatch;
        check($attempts->count() === ($recovered ? 2 : 1), 'launch-child-count');
        if ($recovered) {
            $first = $attempts->first();
            check($first->status->value === 'failed' && $first->error_code === 'conn.launch_first_message_unconfirmed'
                && $first->input['intent']['action'] === 'launch'
                && ($first->state['conn_launch_owner'] ?? null) === $id, 'launch-first-send-failed');
        }
        $child = $attempts->last();
        check($child->status->value === 'succeeded' && ($child->state['conn_launch_owner'] ?? null) === $id, 'launch-child-binding');
        if ($kind === OperationKinds::ConnLaunchInspect) {
            $preparation = $child->result;
            check($preparation['environment_id'] === $environment->environment_id && $preparation['project_id'] === $record['thread']['project_id']
                && preg_match('/\A[A-Za-z0-9:_-]{1,128}\.[0-9a-f]{64}\z/D', $preparation['incarnation']) === 1, 'launch-inspect-receipt');
        } else {
            check($child->input['intent']['action'] === ($recovered ? 'reconcile-launch' : 'launch'), 'launch-dispatch-action');
            check(Carbon::parse($child->result['accepted_at'])->equalTo(Carbon::parse($record['thread']['accepted_at'])), 'launch-dispatch-receipt');
        }
        $run = $child->state['swamp_run_id'] ?? null;
        $engine = $child->state['engine'] ?? [];
        check($owner === 'rust' ? ($engine['receipt_outcome']['status'] ?? null) === 'succeeded' : Str::isUuid($run), 'launch-child-owner');
        $children[$kind] = ['id' => $child->id, 'run_id' => $run];
        if ($recovered) {
            $children[$kind]['first_send_id'] = $first->id;
            $children[$kind]['first_send_run_id'] = $first->state['swamp_run_id'] ?? null;
        }
        if ($owner === 'rust') {
            $receipts = OperationEngineStep::query()->where('operation_id', $child->id)->get();
            check($receipts->contains(fn (OperationEngineStep $step): bool => $step->status === 'done'
                && $step->first_order_expires_ms !== null), 'launch-child-order-receipt');
            $children[$kind]['receipt_actions'] = $receipts->pluck('action')->all();
        }
    }
    check(($launch->state['launch_dispatch_copy_removed'] ?? null) === $children[OperationKinds::ConnLaunchDispatch]['id'], 'launch-dispatch-retirement');
    if ($owner === 'rust') {
        check(is_string($launch->state['launch_settlement_socket'] ?? null), 'launch-rust-parent-owner');
        check(data_get($child->state, 'engine.receipt_plan.steps') === null, 'launch-rust-retained-private-plan');
        $bus = app(EngineBus::class)->client();
        for ($attempt = 0; $attempt < 50; $attempt++) {
            $orders = $bus->api('STREAM.INFO.ORDERS');
            $receipts = $bus->api('STREAM.INFO.RECEIPTS');
            if (($orders->state->messages ?? null) === 0 && ($receipts->state->messages ?? null) === 0) {
                break;
            }
            usleep(100_000);
        }
        check(($orders->state->messages ?? null) === 0, 'launch-unacknowledged-orders');
        check(($receipts->state->messages ?? null) === 0, 'launch-unacknowledged-receipts');
    }

    return ['owner' => $owner, 'parent_id' => $id, 'children' => $children,
        ...($owner === 'rust' ? ['pending_orders' => $orders->state->messages, 'pending_receipts' => $receipts->state->messages] : []),
        'launch' => ['status' => $record['status'], 'phase' => $record['phase'], 'readiness' => $record['readiness'],
            'requested_provider_available' => $preparation['requested_provider_available'], 'model_selection' => $preparation['model_selection'],
            'exact_guest_message' => true, 'published_once' => true, 'idempotent_replay' => true,
            'private_intent_removed' => true, 'recovered_read_only' => $lostReply]];
}
