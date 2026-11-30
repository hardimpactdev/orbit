<?php

declare(strict_types=1);

namespace App\Http\Requests\Nodes;

use App\Domain\Analytics\AnalyticsRoleSettings;
use App\Domain\Nodes\RoleName;
use App\Http\Requests\TopLevelJsonObjectInspector;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\Rule;
use Illuminate\Validation\ValidationException;
use UnexpectedValueException;

final class AddNodeRoleRequest extends FormRequest
{
    /** @return array<string, list<mixed>> */
    public function rules(): array
    {
        return [
            'role' => ['required', 'string', Rule::enum(RoleName::class)],
            'converge_existing' => ['sometimes', 'boolean', $this->strictBoolean(...)],
            // A role convergence compares with no phase digest record (docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change).
            'full' => ['sometimes', 'boolean', 'prohibited_unless:converge_existing,true', $this->strictBoolean(...)],
            // Written out, not shared through a method, so the API reference reads the integer type.
            'postgres_process_id' => ['required_if:role,analytics', 'prohibited_unless:role,analytics', 'integer', 'min:1', $this->strictPositiveInteger(...)],
            'clickhouse_process_id' => ['required_if:role,analytics', 'prohibited_unless:role,analytics', 'integer', 'min:1', $this->strictPositiveInteger(...)],
            // The CLIs of the agent role (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r3-clients-input-and-client-profile); none named
            // selects every routed one.
            'clients' => ['sometimes', 'prohibited_unless:role,agent', 'array', 'list', 'max:4'],
            'clients.*' => ['string', 'distinct', 'in:claude,codex,antigravity,grok'],
        ];
    }

    /** @return array<string, mixed> */
    public function validationData(): array
    {
        try {
            return app(TopLevelJsonObjectInspector::class)->inspect(
                $this->getContent(),
                ['role', 'converge_existing', 'full', 'postgres_process_id', 'clickhouse_process_id', 'clients'],
            );
        } catch (UnexpectedValueException $exception) {
            throw ValidationException::withMessages(['body' => [$exception->getMessage()]]);
        }
    }

    public function role(): RoleName
    {
        $role = $this->validated('role');

        if (! is_string($role)) {
            throw new UnexpectedValueException('A Node role must be a string.');
        }

        return RoleName::from($role);
    }

    public function convergeExisting(): bool
    {
        return $this->validated('converge_existing', false) === true;
    }

    public function full(): bool
    {
        return $this->validated('full', false) === true;
    }

    /** The storage Processes of the analytics role, or null for every other role. */
    /**
     * The CLIs the agent role selects, when the request names them; an empty list selects every routed one again.
     *
     * @return list<string>|null
     */
    public function agentClients(): ?array
    {
        if ($this->role() !== RoleName::Agent || ! $this->has('clients')) {
            return null;
        }

        return ValidatedData::stringList($this->validated('clients'));
    }

    public function analyticsSettings(): ?AnalyticsRoleSettings
    {
        if ($this->role() !== RoleName::Analytics) {
            return null;
        }

        return new AnalyticsRoleSettings(
            postgresProcessId: $this->integer('postgres_process_id'),
            clickhouseProcessId: $this->integer('clickhouse_process_id'),
        );
    }

    private function strictPositiveInteger(string $attribute, mixed $value, Closure $fail): void
    {
        if (! is_int($value) || $value < 1) {
            $fail("The {$attribute} field must be a positive integer.");
        }
    }

    private function strictBoolean(string $attribute, mixed $value, Closure $fail): void
    {
        if (! is_bool($value)) {
            $fail("The {$attribute} field must be true or false.");
        }
    }
}
