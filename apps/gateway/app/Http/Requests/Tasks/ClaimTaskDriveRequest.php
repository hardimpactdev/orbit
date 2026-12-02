<?php

declare(strict_types=1);

namespace App\Http\Requests\Tasks;

use App\Http\Requests\TopLevelJsonObjectInspector;
use App\Models\Node;
use App\Models\Project;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\Rule;
use Illuminate\Validation\Rules\Exists;
use Illuminate\Validation\ValidationException;
use UnexpectedValueException;

final class ClaimTaskDriveRequest extends FormRequest
{
    /** @return array<string, list<string|Exists>> */
    public function rules(): array
    {
        return [
            'node_id' => ['sometimes', 'integer:strict', 'min:1', Rule::exists(Node::class, 'id')],
            'project_id' => ['sometimes', 'integer:strict', 'min:1', Rule::exists(Project::class, 'id')],
        ];
    }

    /** @return array<string, mixed> */
    public function validationData(): array
    {
        $content = trim($this->getContent());
        if ($content === '' || $content === '[]' || $content === '{}') {
            return [];
        }

        try {
            return app(TopLevelJsonObjectInspector::class)->inspect($content, ['node_id', 'project_id']);
        } catch (UnexpectedValueException $exception) {
            throw ValidationException::withMessages(['body' => [$exception->getMessage()]]);
        }
    }

    public function idempotencyKey(): string
    {
        $keys = $this->headers->all('Idempotency-Key');
        $key = $keys[0] ?? '';

        if (count($keys) !== 1 || preg_match('/\Adrive:[A-Za-z0-9._:-]{1,120}\z/D', (string) $key) !== 1) {
            throw ValidationException::withMessages([
                'Idempotency-Key' => ['Idempotency-Key header is required and must match drive:<key>.'],
            ]);
        }

        return $key;
    }

    public function nodeId(): ?int
    {
        return is_int($this->validated('node_id')) ? $this->validated('node_id') : null;
    }

    public function projectId(): ?int
    {
        return is_int($this->validated('project_id')) ? $this->validated('project_id') : null;
    }
}
