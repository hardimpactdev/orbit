<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Requests;

use App\Domain\Tasks\ThreadUsage;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\Validator;

/**
 * One Conn thread's usage snapshot (docs/reference/conn.md#thread-usage): the thread, its parent and root, the snapshot's revision, the
 * agent that ran it, and its usage. `input_tokens` includes `cached_input_tokens`. A root names itself as its root and has no parent.
 */
final class RecordConnThreadUsageRequest extends FormRequest
{
    /** @return array<string, list<string>> */
    public function rules(): array
    {
        return [
            'thread_id' => ['required', 'string', 'max:255'],
            'parent_thread_id' => ['nullable', 'string', 'max:255'],
            'root_thread_id' => ['required', 'string', 'max:255'],
            'revision' => ['required', 'integer:strict', 'min:0'],
            'driver' => ['nullable', 'string', 'max:255'],
            'provider_instance_id' => ['nullable', 'string', 'max:255'],
            'model' => ['nullable', 'string', 'max:255'],
            'usage' => ['required', 'array'],
            'usage.status' => ['nullable', 'string', 'max:64'],
            'usage.tokens' => ['required', 'integer:strict', 'min:0'],
            'usage.input_tokens' => ['required', 'integer:strict', 'min:0'],
            'usage.cached_input_tokens' => ['required', 'integer:strict', 'min:0', 'lte:usage.input_tokens'],
            'usage.cache_creation_tokens' => ['nullable', 'integer:strict', 'min:0'],
            'usage.output_tokens' => ['required', 'integer:strict', 'min:0'],
            'usage.reasoning_tokens' => ['nullable', 'integer:strict', 'min:0'],
            'usage.peak_context_tokens' => ['nullable', 'integer:strict', 'min:0'],
            'usage.model_calls' => ['required', 'integer:strict', 'min:0'],
            'usage.tool_uses' => ['nullable', 'integer:strict', 'min:0'],
            'usage.turn_count' => ['nullable', 'integer:strict', 'min:0'],
            'usage.duration_ms' => ['nullable', 'integer:strict', 'min:0'],
            'usage.cost_usd' => ['nullable', 'numeric:strict', 'min:0'],
            /**
             * Per-model usage keyed by model name.
             *
             * @var array<string, array{tokens?: int|null, input_tokens?: int|null, cached_input_tokens?: int|null, cache_creation_tokens?: int|null, output_tokens?: int|null, reasoning_tokens?: int|null, peak_context_tokens?: int|null, model_calls?: int|null, tool_uses?: int|null, turn_count?: int|null, duration_ms?: int|null, cost_usd?: float|null}>|null
             */
            'usage.by_model' => ['nullable', 'array'],
        ];
    }

    /** @return list<\Closure(Validator): void> */
    public function after(): array
    {
        return [function (Validator $validator): void {
            $root = $this->input('root_thread_id') === $this->input('thread_id');
            if ($root && $this->input('parent_thread_id') !== null) {
                $validator->errors()->add('parent_thread_id', 'A root thread has no parent.');
            }
            if (! $root && $this->input('parent_thread_id') === null) {
                $validator->errors()->add('parent_thread_id', 'A child thread names its parent.');
            }
            $raw = json_decode($this->getContent(), false);
            $hasRawByModel = is_object($raw) && is_object($raw->usage ?? null) && property_exists($raw->usage, 'by_model');
            $rawByModel = $hasRawByModel ? $raw->usage->by_model : null;
            if (($hasRawByModel && $rawByModel !== null) || $this->input('usage.by_model') !== null) {
                if (! $rawByModel instanceof \stdClass) {
                    $validator->errors()->add('usage.by_model', 'The by_model field must be a JSON object keyed by model name.');

                    return;
                }
                $allowed = array_flip([...ThreadUsage::ModelCounts, 'cost_usd']);
                foreach (get_object_vars($rawByModel) as $model => $rawEntry) {
                    if ($model === '' || ! $rawEntry instanceof \stdClass) {
                        $validator->errors()->add('usage.by_model', 'Each by_model entry must be a JSON object keyed by model name.');

                        break;
                    }
                    $entry = get_object_vars($rawEntry);
                    $unknown = array_keys(array_diff_key($entry, $allowed));
                    if ($unknown !== []) {
                        $validator->errors()->add("usage.by_model.{$model}", 'Unexpected by_model field(s): '.implode(', ', $unknown).'.');
                    }
                    foreach (ThreadUsage::ModelCounts as $key) {
                        $count = $entry[$key] ?? null;
                        if ($count !== null && (! is_int($count) || $count < 0)) {
                            $validator->errors()->add("usage.by_model.{$model}.{$key}", "The {$key} field must be a non-negative integer.");
                        }
                    }
                    $cost = $entry['cost_usd'] ?? null;
                    if ($cost !== null && ((! is_int($cost) && ! is_float($cost)) || $cost < 0)) {
                        $validator->errors()->add("usage.by_model.{$model}.cost_usd", 'The cost_usd field must be a non-negative number.');
                    }
                }
            }
        }];
    }

    public function threadId(): string
    {
        return $this->string('thread_id')->toString();
    }

    /**
     * The validated body, as Conn Server sent it.
     *
     * @return array{thread_id: string, parent_thread_id: string|null, root_thread_id: string, revision: int, driver: string|null,
     *     provider_instance_id: string|null, model: string|null, usage: array<string, mixed>}
     */
    public function body(): array
    {
        $body = $this->validated();

        /** @var array{thread_id: string, parent_thread_id: string|null, root_thread_id: string, revision: int, driver: string|null, provider_instance_id: string|null, model: string|null, usage: array<string, mixed>} */
        return [
            'thread_id' => $body['thread_id'],
            'parent_thread_id' => $body['parent_thread_id'] ?? null,
            'root_thread_id' => $body['root_thread_id'],
            'revision' => $body['revision'],
            'driver' => $body['driver'] ?? null,
            'provider_instance_id' => $body['provider_instance_id'] ?? null,
            'model' => $body['model'] ?? null,
            'usage' => $body['usage'],
        ];
    }
}
