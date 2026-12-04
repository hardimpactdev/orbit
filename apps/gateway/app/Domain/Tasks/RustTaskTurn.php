<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineRun;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Infrastructure\Activity\CommandActivityInputSanitizer;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\AgentThread;
use App\Models\Operation;
use App\Support\ValidatedData;
use RuntimeException;

/** Selects an exact idle implementer continuation and binds it to the admitted guest. */
final readonly class RustTaskTurn
{
    private const array Actions = ['incus.instance.read', 'account.read', 'guest.thread.read', 'guest.thread.send', 'guest.thread.run.stop'];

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
        $options = $turn['expected_options'];
        if (! is_int($node) || ! is_array($runtime) || ! is_array($options)) {
            return null;
        }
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
        $config = $facts['runtime']['config'] ?? null;
        $generation = is_array($config) ? ($config['volatile.uuid'] ?? null) : null;
        $uid = $facts['account']['uid'] ?? null;
        $home = $facts['account']['home'] ?? null;
        if (! is_string($generation) || ! is_int($uid) || $uid < 1000 || $home !== '/home/agent') {
            return null;
        }

        if (! array_is_list($options)) {
            $named = ValidatedData::object($options);
            $options = array_map(static fn (string $id, mixed $value): array => ['id' => $id, 'value' => $value], array_keys($named), array_values($named));
        }
        $input = [...$runtime, 'generation' => $generation, 'user' => 'agent', 'uid' => $uid, 'home' => $home,
            'node' => $turn['node'], 'program' => $turn['t3'], 'workspace' => TaskInstanceWorkspace::Root,
            'request' => [
                'thread_id' => $turn['t3_thread_id'], 'message_id' => $turn['message_id'],
                'provider' => $turn['expected_provider'], 'model' => $turn['expected_model'], 'options' => $options,
                'runtime_mode' => 'full-access',
            ]];
        $threadFacts = $this->plans->read($node, ['turn' => ['guest.thread.read', $input]]);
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
        $turn = ValidatedData::object($operation->input['turn']);
        $plaintext = json_encode([
            'context' => ['action' => 'guest.thread.send', 'step' => $operation->id.':send-turn',
                'node' => (string) $operation->node_id, 'input' => $send],
            'text' => $turn['prompt'],
        ], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE);
        $ciphertext = base64_encode(sodium_crypto_box_seal($plaintext, $target['recipient']));
        sodium_memzero($plaintext);
        $send['sealed_text'] = ['blob' => ['content' => $ciphertext]];
        $read = [...$target['input'], 'seal_to' => ExecutorOrderSigner::fromConfig()->sealRecipient()];
        $read['request'] = [...ValidatedData::object($read['request']), 'capture' => true];
        $this->plans->bind($operation, [
            'send-turn' => ['action' => 'guest.thread.send', 'input' => $send, 'receipt_expect' => (object) []],
            'observe-turn' => ['action' => 'guest.thread.read', 'input' => $read, 'expect' => (object) []],
            'stop-turn' => ['action' => 'guest.thread.run.stop', 'input' => $target['input'], 'receipt_expect' => (object) [],
                'cleanup_after' => 'send-turn'],
        ]);
    }

    /** @return array<string,mixed> */
    public function outcome(Operation $operation): array
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? []);
        $outcome = $engine['receipt_outcome'] ?? null;
        if (! is_array($outcome) || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }
        $times = (new EngineRun($operation->id, [], $engine['started_ms'], $engine['finished_ms']))->times();
        $result = ValidatedData::object($outcome['turn']);
        if (is_string($sealed = $result['sealed_result'] ?? null)) {
            $redactor = app(CommandActivityInputSanitizer::class);
            $payload = ValidatedData::object(json_decode(ExecutorOrderSigner::fromConfig()->open($sealed), true, flags: JSON_THROW_ON_ERROR));
            $result['transcript'] = array_map(static function (mixed $item) use ($redactor): array {
                $entry = ValidatedData::object($item);
                $entry['text'] = $redactor->redactText(ValidatedData::string($entry['text']));

                return $entry;
            }, self::rows($payload['transcript']));
            $result['questions'] = array_map(static function (mixed $item) use ($redactor): array {
                $question = ValidatedData::object($item);
                foreach (['header', 'question', 'initial_answer'] as $field) {
                    if (is_string($question[$field] ?? null)) {
                        $question[$field] = $redactor->redactText($question[$field]);
                    }
                }
                $question['options'] = array_map(static function (mixed $item) use ($redactor): array {
                    $option = ValidatedData::object($item);

                    return [...$option, 'label' => $redactor->redactText(ValidatedData::string($option['label'])),
                        'description' => $redactor->redactText(ValidatedData::string($option['description']))];
                }, self::rows($question['options']));

                return $question;
            }, self::rows($payload['questions']));
        }
        unset($result['sealed_result']);

        return [...$times, 'status' => $outcome['status'], 'result' => ['turn' => $result]];
    }

    /** @return list<mixed> */
    private static function rows(mixed $value): array
    {
        if (! is_array($value) || ! array_is_list($value)) {
            throw new RuntimeException('engine.receipt_outcome_invalid');
        }

        return $value;
    }
}
