<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineRun;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Infrastructure\Activity\CommandActivityInputSanitizer;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\AgentThread;
use App\Models\Operation;
use RuntimeException;

/** Selects an exact idle implementer continuation and binds it to the admitted guest. */
final readonly class RustTaskTurn
{
    private const array Actions = ['incus.instance.read', 'account.read', 't3.thread.read', 't3.thread.send', 't3.run.stop'];

    public function __construct(private RustReceiptPlan $plans) {}

    /** @param array<string,mixed> $intent
     * @return array{input: array<string,mixed>, recipient: string}|null
     */
    public function select(array $intent): ?array
    {
        $turn = $intent['turn'];
        if (! is_array($turn) || $intent['role'] !== 'implementer' || $turn['thread'] !== 'continue'
            || $turn['candidate'] !== null || $turn['settle'] !== [] || $turn['answered'] !== []
            || $turn['provider'] !== null || ! in_array($turn['admission'], [TaskTurn::Confirmed, TaskTurn::Overwritten], true)
            || ! is_string($turn['t3_thread_id']) || $turn['t3_thread_id'] === '') {
            return null;
        }
        $thread = AgentThread::query()->find($intent['thread_id']);
        if (! $thread instanceof AgentThread || $thread->questions !== null) {
            return null;
        }
        $node = $intent['node_id'];
        $runtime = $intent['runtime'];
        $recipient = config()->array('orbit.rust_task_turn_recipients')[$node] ?? null;
        $recipient = is_string($recipient) ? base64_decode($recipient, true) : false;
        if (! is_string($recipient) || strlen($recipient) !== SODIUM_CRYPTO_BOX_PUBLICKEYBYTES
            || ! $this->plans->available('tasks.copy_turn', $node, self::Actions, [])) {
            return null;
        }
        $facts = $this->plans->read($node, [
            'runtime' => ['incus.instance.read', [...$runtime, 'timeout_seconds' => 2]],
            'account' => ['account.read', ['user' => 'agent', 'at' => ['instance' => $runtime]]],
        ]);
        if ($facts === null || ($facts['runtime']['status'] ?? null) !== 'Running') {
            return null;
        }
        $generation = $facts['runtime']['config']['volatile.uuid'] ?? null;
        $uid = $facts['account']['uid'] ?? null;
        $home = $facts['account']['home'] ?? null;
        if (! is_string($generation) || ! is_int($uid) || $uid < 1000 || $home !== '/home/agent') {
            return null;
        }

        $options = $turn['expected_options'];
        if (! array_is_list($options)) {
            $options = array_map(static fn (string $id, mixed $value): array => ['id' => $id, 'value' => $value], array_keys($options), array_values($options));
        }
        $input = [...$runtime, 'generation' => $generation, 'user' => 'agent', 'uid' => $uid, 'home' => $home,
            'node' => $turn['node'], 'program' => $turn['t3'], 'workspace' => TaskInstanceWorkspace::Root,
            'request' => [
                'thread_id' => $turn['t3_thread_id'], 'message_id' => $turn['message_id'],
                'provider' => $turn['expected_provider'], 'model' => $turn['expected_model'], 'options' => $options,
                'runtime_mode' => 'full-access',
            ]];
        $threadFacts = $this->plans->read($node, ['turn' => ['t3.thread.read', $input]]);
        if (($threadFacts['turn']['idle'] ?? null) !== true || ($threadFacts['turn']['settings_match'] ?? null) !== true
            || ($threadFacts['turn']['message_id'] ?? null) !== null || ($threadFacts['turn']['thread_id'] ?? null) !== $turn['t3_thread_id']) {
            return null;
        }

        return ['input' => $input, 'recipient' => $recipient];
    }

    /** @param array{input: array<string,mixed>, recipient: string} $target */
    public function bind(Operation $operation, array $target): void
    {
        $send = [...$target['input'], 'sealed_text' => null];
        $plaintext = json_encode([
            'context' => ['action' => 't3.thread.send', 'step' => $operation->id.':send-turn',
                'node' => (string) $operation->node_id, 'input' => $send],
            'text' => $operation->input['turn']['prompt'],
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE);
        $ciphertext = base64_encode(sodium_crypto_box_seal($plaintext, $target['recipient']));
        sodium_memzero($plaintext);
        $send['sealed_text'] = ['blob' => ['content' => $ciphertext]];
        $read = [...$target['input'], 'seal_to' => ExecutorOrderSigner::fromConfig()->sealRecipient()];
        $read['request']['capture'] = true;
        $this->plans->bind($operation, [
            'send-turn' => ['action' => 't3.thread.send', 'input' => $send, 'receipt_expect' => (object) []],
            'observe-turn' => ['action' => 't3.thread.read', 'input' => $read, 'expect' => (object) []],
            'stop-turn' => ['action' => 't3.run.stop', 'input' => $target['input'], 'receipt_expect' => (object) [],
                'cleanup_after' => 'send-turn'],
        ]);
    }

    /** @return array<string,mixed> */
    public function outcome(Operation $operation): array
    {
        $engine = $operation->state['engine'] ?? [];
        $outcome = $engine['receipt_outcome'] ?? null;
        if (! is_array($outcome) || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }
        $times = (new EngineRun($operation->id, [], $engine['started_ms'], $engine['finished_ms']))->times();
        $result = $outcome['turn'];
        if (is_string($sealed = $result['sealed_result'] ?? null)) {
            $redactor = app(CommandActivityInputSanitizer::class);
            $payload = json_decode(ExecutorOrderSigner::fromConfig()->open($sealed), true, flags: JSON_THROW_ON_ERROR);
            $result['transcript'] = array_map(static function (array $entry) use ($redactor): array {
                $entry['text'] = $redactor->redactText($entry['text']);

                return $entry;
            }, $payload['transcript']);
            $result['questions'] = array_map(static function (array $question) use ($redactor): array {
                foreach (['header', 'question', 'initial_answer'] as $field) {
                    if (is_string($question[$field] ?? null)) {
                        $question[$field] = $redactor->redactText($question[$field]);
                    }
                }
                $question['options'] = array_map(static fn (array $option): array => [
                    ...$option, 'label' => $redactor->redactText($option['label']),
                    'description' => $redactor->redactText($option['description']),
                ], $question['options']);

                return $question;
            }, $payload['questions']);
        }
        unset($result['sealed_result']);

        return [...$times, 'status' => $outcome['status'], 'result' => ['turn' => $result]];
    }
}
