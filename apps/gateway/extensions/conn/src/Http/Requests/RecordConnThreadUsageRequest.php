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
        $counts = [];
        foreach (ThreadUsage::Required as $key) {
            $counts['usage.'.$key] = ['required', 'integer:strict', 'min:0'];
        }
        foreach (ThreadUsage::Optional as $key) {
            $counts['usage.'.$key] = ['nullable', 'integer:strict', 'min:0'];
        }
        foreach (ThreadUsage::ModelCounts as $key) {
            $counts['usage.by_model.*.'.$key] = ['nullable', 'integer:strict', 'min:0'];
        }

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
            ...$counts,
            'usage.cached_input_tokens' => ['required', 'integer:strict', 'min:0', 'lte:usage.input_tokens'],
            'usage.cost_usd' => ['nullable', 'numeric:strict', 'min:0'],
            'usage.by_model' => ['nullable', 'array'],
            'usage.by_model.*' => ['array'],
            'usage.by_model.*.cost_usd' => ['nullable', 'numeric:strict', 'min:0'],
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
