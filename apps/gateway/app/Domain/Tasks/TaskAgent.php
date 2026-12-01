<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Instances\InstanceContainer;
use App\Domain\Shared\ResourceOperationException;
use App\Models\AgentThread;
use App\Models\InstanceRuntime;
use App\Models\Project;
use App\Models\Task;
use App\Rules\NotBlank;
use Illuminate\Validation\Rule;
use Illuminate\Validation\Rules\In;
use Illuminate\Validation\ValidationException;

/**
 * The agent of each role of a task copy turn: its provider, model and effort (docs/reference/tasks.md#copy-turn-agents). Each value
 * comes from the group's `<role>_agent_<value>` column, else from the Project's `task_<role>_<value>` default, else from the
 * Gateway's `orbit.tasks.copy_agents`, and reaches the provider as resolved: a role the provider cannot honour is refused
 * (self::refusal), when a request sets it and again at a turn's admission, never changed. The group's task VM columns
 * `implementer_model` and `reviewer_model` are never read here.
 * The provider and the effort pick the copy's T3 provider instance, which Orbit writes into the copy's T3 settings
 * (InstanceContainer::offered). What each provider accepts has one source, InstanceContainer: Claude's and Codex's efforts, and
 * Antigravity's models with the efforts of each. T3 offers Claude and Codex models in a catalog it fetches itself, so the turn's first
 * step checks such a model in the copy.
 */
final readonly class TaskAgent
{
    public const array Values = ['provider', 'model', 'effort'];

    /** A model slug as T3's `--model` takes it. */
    public const string ModelPattern = '/\A[A-Za-z0-9][A-Za-z0-9._:-]{0,127}\z/D';

    /** What self::ModelPattern accepts, as a refusal says it. */
    private const string ModelSyntax = 'A model name starts with a letter or digit and has up to 128 letters, digits, dots, underscores, colons and hyphens.';

    /**
     * The request and response fields of the values: `implementer_provider` … for a group, `task_implementer_provider` … for a
     * Project with `task_`. A Project field is its column; a group field maps to its column through groupColumns().
     *
     * @return list<string>
     */
    public static function fields(string $prefix = ''): array
    {
        $columns = [];
        foreach (TaskThreadRole::cases() as $role) {
            foreach (self::Values as $value) {
                $columns[] = $prefix.$role->value.'_'.$value;
            }
        }

        return $columns;
    }

    /** @return array<string, list<string|In|NotBlank>> */
    public static function rules(string $prefix = ''): array
    {
        $rules = [];
        foreach (TaskThreadRole::cases() as $role) {
            $key = $prefix.$role->value.'_';
            $rules[$key.'provider'] = ['sometimes', new NotBlank, 'nullable', 'string', Rule::in(array_keys(InstanceContainer::copyProviders()))];
            $rules[$key.'model'] = ['sometimes', new NotBlank, 'nullable', 'string', 'max:128', 'regex:'.self::ModelPattern];
            $rules[$key.'effort'] = ['sometimes', new NotBlank, 'nullable', 'string', Rule::in(array_values(array_unique(array_merge(...array_values(InstanceContainer::copyProviders())))))];
        }

        return $rules;
    }

    /**
     * The messages of self::rules: an unknown provider or effort, or a model that is no model name, names its field, the value and what
     * is accepted, as self::refusal names a resolved role's.
     *
     * @return array<string, string>
     */
    public static function messages(string $prefix = ''): array
    {
        $accepted = [];
        foreach (InstanceContainer::copyProviders() as $provider => $efforts) {
            $accepted[] = $provider.' accepts '.self::listed($efforts).($provider === 'antigravity' ? ' by model' : '');
        }
        $messages = [];
        foreach (TaskThreadRole::cases() as $role) {
            $key = $prefix.$role->value.'_';
            $messages[$key.'provider.in'] = "The {$role->value} provider :input is no task copy provider; the providers are ".self::listed(array_keys(InstanceContainer::copyProviders())).'.';
            $messages[$key.'model.regex'] = "The {$role->value} model :input is no model name. ".self::ModelSyntax;
            $messages[$key.'effort.in'] = "The {$role->value} effort :input is no effort of a task copy provider; ".implode('; ', $accepted).'.';
        }

        return $messages;
    }

    /**
     * The values a validated request sends, keyed by field; null clears one.
     *
     * @param  array<array-key, mixed>  $validated
     * @return array<string, string|null>
     */
    public static function provided(array $validated, string $prefix = ''): array
    {
        $provided = [];
        foreach (self::fields($prefix) as $field) {
            if (array_key_exists($field, $validated)) {
                $provided[$field] = is_string($validated[$field]) ? $validated[$field] : null;
            }
        }

        return $provided;
    }

    /** The group column of a role's value: `implementer_agent_model` for `implementer` and `model`. */
    public static function groupColumn(TaskThreadRole $role, string $value): string
    {
        return $role->value.'_agent_'.$value;
    }

    /**
     * Group values keyed by field, as provided() reads them, keyed by group column instead.
     *
     * @param  array<string, string|null>  $provided
     * @return array<string, string|null>
     */
    public static function groupColumns(array $provided): array
    {
        $columns = [];
        foreach (TaskThreadRole::cases() as $role) {
            foreach (self::Values as $value) {
                if (array_key_exists($role->value.'_'.$value, $provided)) {
                    $columns[self::groupColumn($role, $value)] = $provided[$role->value.'_'.$value];
                }
            }
        }

        return $columns;
    }

    /**
     * Each value of the role and where it comes from: `group`, `project` or `gateway`.
     *
     * @return array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}
     */
    public static function resolve(Task $group, TaskThreadRole $role): array
    {
        return self::resolveFrom($group->project, $role, static fn (string $value): mixed => $group->getAttribute(self::groupColumn($role, $value)));
    }

    /**
     * Each value of the role as the Project's defaults and the Gateway's resolve it, with no group.
     *
     * @return array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}
     */
    public static function resolveProject(Project $project, TaskThreadRole $role): array
    {
        return self::resolveFrom($project, $role, static fn (): mixed => null);
    }

    /**
     * Why the provider cannot honour the role's resolved values, keyed by the field of the value it names and with that value's source;
     * null when it can. Claude and Codex take their own efforts and any model, which the copy's T3 checks; Antigravity takes its models,
     * each at its own efforts (InstanceContainer::AntigravityModels).
     *
     * @param  array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}  $resolved
     * @return array{value: string, source: string, message: string}|null
     */
    public static function refusal(TaskThreadRole $role, array $resolved): ?array
    {
        ['provider' => $provider, 'model' => $model, 'effort' => $effort] = $resolved;
        $named = static fn (string $value, array $of): string => "The {$role->value} {$value} {$of['value']} (from the "
            .match ($of['source']) {
                'project' => 'Project', 'gateway' => 'Gateway', default => $of['source']
            }.')';
        $refused = static fn (string $value, string $message): array => ['value' => $value, 'source' => $resolved[$value]['source'], 'message' => $message];
        $efforts = InstanceContainer::copyProviders()[$provider['value']] ?? null;
        if ($efforts === null) {
            return $refused('provider', $named('provider', $provider).' is no task copy provider; the providers are '.self::listed(array_keys(InstanceContainer::copyProviders())).'.');
        }
        if ($provider['value'] === 'antigravity') {
            $efforts = InstanceContainer::AntigravityModels[$model['value']] ?? null;
            if ($efforts === null) {
                return $refused('model', $named('model', $model).' is no Antigravity model; antigravity accepts '.self::listed(array_keys(InstanceContainer::AntigravityModels))
                    .". Set the {$role->value} model.");
            }
            if (! in_array($effort['value'], $efforts, true)) {
                return $refused('effort', $named('effort', $effort)." is not offered for {$model['value']} on antigravity; it accepts ".self::listed($efforts).'.');
            }

            return null;
        }
        if (preg_match(self::ModelPattern, $model['value']) !== 1) {
            return $refused('model', $named('model', $model).' is no model name. '.self::ModelSyntax);
        }
        if (! in_array($effort['value'], $efforts, true)) {
            return $refused('effort', $named('effort', $effort)." is no {$provider['value']} effort; {$provider['value']} accepts ".self::listed($efforts).'.');
        }

        return null;
    }

    /**
     * Refuses, as a validation failure on the field of the refused value, a role whose resolved values its provider cannot honour
     * (self::refusal). A new group checks both roles; a change checks each role it sets any value of, keyed by field in `$provided`,
     * as a whole: a value stored before the rule surfaces at the turn's admission.
     *
     * @param  array<string, string|null>|null  $provided  null for a new group
     */
    public static function assertGroupHonours(Task $group, ?array $provided = null): void
    {
        self::assertHonoured($provided, '', static fn (TaskThreadRole $role): array => self::resolve($group, $role));
    }

    /**
     * The Project's own defaults as self::assertGroupHonours checks a changed group's: each role `$provided` sets resolves, as a whole,
     * from the Project and the Gateway. No group changes: a group's role that a changed default leaves unhonoured is refused at its
     * turn's admission.
     *
     * @param  array<string, string|null>  $provided  keyed by `task_` field
     */
    public static function assertProjectHonours(Project $project, array $provided): void
    {
        self::assertHonoured($provided, 'task_', static fn (TaskThreadRole $role): array => self::resolveProject($project, $role));
    }

    /**
     * The agent a new copy thread of the role starts with, in the copy of `$runtime`. A provider and effort the copy's T3 has no
     * instance for, such as Antigravity in a copy made before it, is refused here, before Swamp runs anything, with what the copy offers;
     * so is a role its provider cannot honour, such as one whose Project default changed since the group was set (self::refusal), and a
     * provider or model the AI router's authoritative snapshot does not offer (`$routedModels`).
     *
     * @param  array<string, list<string>>|null  $routedModels
     * @param  array{models: array<string, list<string>>|null, aliases: array<string, array<string, string>>}|null  $copyCatalog
     * @return array{provider: string, instance: string, model: string, effort: string, options: array{thought_level: string}|list<array{id: string, value: string}>}
     */
    public static function forNewThread(Task $group, TaskThreadRole $role, InstanceRuntime $runtime, ?array $routedModels = null, ?array $copyCatalog = null): array
    {
        $resolved = self::resolve($group, $role);
        ['provider' => ['value' => $provider], 'model' => ['value' => $model], 'effort' => ['value' => $effort]] = $resolved;
        $refusal = self::refusal($role, $resolved);
        if ($refusal !== null) {
            throw new ResourceOperationException('tasks.agent_unsupported', $refusal['message'], 422,
                details: ['role' => $role->value, 'field' => $role->value.'_'.$refusal['value'], 'source' => $refusal['source']]);
        }
        $catalog = $copyCatalog ?? InstanceContainer::copyCatalog($runtime);
        self::assertCopyOffers($role, $resolved, $runtime, $catalog['models']);
        self::assertRouterOffers($role, $resolved, $routedModels, $catalog['aliases']);

        return ['provider' => $provider, 'instance' => InstanceContainer::providerInstance($provider, $effort), 'model' => $model,
            'effort' => $effort, 'options' => InstanceContainer::providerOptions($provider, $effort)];
    }

    /**
     * Checks that the copy (when the group already owns one) and the AI router's authoritative snapshot (when available) can run each
     * role whose values `$provided` touches, so an unoffered provider, effort or model fails fast at update time.
     *
     * @param  array<string, string|null>  $provided  keyed by field
     * @param  array<string, list<string>>|null  $routedModels
     * @param  array{models: array<string, list<string>>|null, aliases: array<string, array<string, string>>}|null  $copyCatalog
     */
    public static function assertGroupOffered(Task $group, array $provided, ?InstanceRuntime $runtime, ?array $routedModels, ?array $copyCatalog = null): void
    {
        $catalog = $runtime instanceof InstanceRuntime ? ($copyCatalog ?? InstanceContainer::copyCatalog($runtime)) : null;
        foreach (TaskThreadRole::cases() as $role) {
            $changed = array_filter(self::Values, static fn (string $value): bool => array_key_exists($role->value.'_'.$value, $provided));
            if ($changed === []) {
                continue;
            }
            $resolved = self::resolve($group, $role);
            if ($runtime instanceof InstanceRuntime) {
                self::assertCopyOffers($role, $resolved, $runtime, $catalog['models'] ?? null);
            }
            self::assertRouterOffers($role, $resolved, $routedModels, $catalog['aliases'] ?? []);
        }
    }

    /**
     * Whether `$thread` runs the same provider and base model as `$resolved`. When true, an effort-only switch continues `$thread`
     * at the new effort (reconfiguring `modelSelection` before sending the turn) instead of starting a new thread.
     *
     * @param  array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}  $resolved
     */
    public static function matchesProviderAndModel(AgentThread $thread, array $resolved): bool
    {
        ['provider' => ['value' => $provider], 'model' => ['value' => $model]] = $resolved;
        if (InstanceContainer::instanceProvider($thread->provider_instance) !== $provider) {
            return false;
        }
        if ($thread->model === $model) {
            return true;
        }
        if ($provider === 'antigravity' && is_string($thread->model) && is_string($thread->effort)) {
            return $thread->model === $model.'-'.$thread->effort;
        }

        return false;
    }

    /**
     * Whether `$thread` already runs the role's exact resolved provider, model and effort (no reconfiguration or new thread needed).
     *
     * @param  array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}  $resolved
     */
    public static function matchesThread(AgentThread $thread, array $resolved): bool
    {
        ['provider' => ['value' => $provider], 'model' => ['value' => $model], 'effort' => ['value' => $effort]] = $resolved;
        if ($thread->provider_instance !== InstanceContainer::providerInstance($provider, $effort) || $thread->effort !== $effort) {
            return false;
        }

        return $thread->model === $model
            || ($provider === 'antigravity' && $thread->model === $model.'-'.$effort);
    }

    /**
     * Parses a copy readback's `provider_instance` and `model` into the `AgentThread` columns (`provider_instance`, `model`, `effort`),
     * so a thread switched in place in the copy is tracked accurately. Returns null when the readback names no known provider instance.
     *
     * @return array{provider_instance: string, model: string, effort: string|null}|null
     */
    public static function observedSettings(?string $providerInstance, ?string $model, mixed $options = null): ?array
    {
        if (! is_string($providerInstance) || $providerInstance === '' || ! is_string($model) || $model === '') {
            return null;
        }
        $provider = InstanceContainer::instanceProvider($providerInstance);
        if ($provider === null) {
            return null;
        }
        if ($provider === 'antigravity') {
            foreach (InstanceContainer::AntigravityModels as $base => $efforts) {
                foreach ($efforts as $effort) {
                    if ($model === $base.'-'.$effort) {
                        return ['provider_instance' => $providerInstance, 'model' => $base, 'effort' => $effort];
                    }
                }
            }
            $thoughtLevel = is_array($options) && is_string($options['thought_level'] ?? null) && $options['thought_level'] !== ''
                ? $options['thought_level']
                : null;

            return ['provider_instance' => $providerInstance, 'model' => $model, 'effort' => $thoughtLevel];
        }
        $effort = strtolower(substr($providerInstance, strlen($provider)));

        return ['provider_instance' => $providerInstance, 'model' => $model, 'effort' => $effort !== '' ? $effort : null];
    }

    /**
     * Compact `from` / `to` snapshot of a resolved role for switch activity records.
     *
     * @param  array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}  $resolved
     * @return array{provider: string, model: string, effort: string, sources: array{provider: string, model: string, effort: string}}
     */
    public static function switchSnapshot(array $resolved): array
    {
        return [
            'provider' => $resolved['provider']['value'],
            'model' => $resolved['model']['value'],
            'effort' => $resolved['effort']['value'],
            'sources' => [
                'provider' => $resolved['provider']['source'],
                'model' => $resolved['model']['source'],
                'effort' => $resolved['effort']['source'],
            ],
        ];
    }

    /**
     * @param  array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}  $resolved
     * @param  array<string, list<string>>|null  $manifestModels
     */
    private static function assertCopyOffers(TaskThreadRole $role, array $resolved, InstanceRuntime $runtime, ?array $manifestModels): void
    {
        ['provider' => ['value' => $provider], 'model' => ['value' => $model], 'effort' => ['value' => $effort]] = $resolved;
        $offered = InstanceContainer::offered($runtime);
        if (! in_array($effort, $offered[$provider] ?? [], true)) {
            throw new ResourceOperationException('tasks.copy_turn_unoffered', "The task copy's T3 offers no provider instance for {$provider} at {$effort} effort.", 422,
                details: ['role' => $role->value, 'provider' => $resolved['provider'], 'effort' => $resolved['effort'], 'offered' => $offered]);
        }
        if ($provider === 'claude' && $manifestModels !== null && array_key_exists('claude', $manifestModels)
            && ! in_array($model, $manifestModels['claude'], true)) {
            throw new ResourceOperationException('tasks.copy_turn_model_unoffered', "The task copy's model catalog does not offer {$model} on {$provider} for the {$role->value}.", 422,
                details: ['role' => $role->value, 'provider' => $resolved['provider'], 'model' => $resolved['model'], 'offered' => $manifestModels['claude']]);
        }
    }

    /**
     * @param  array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}  $resolved
     * @param  array<string, list<string>>|null  $routedModels
     * @param  array<string, array<string, string>>  $manifestAliases
     */
    private static function assertRouterOffers(TaskThreadRole $role, array $resolved, ?array $routedModels, array $manifestAliases = []): void
    {
        if ($routedModels === null) {
            return;
        }
        ['provider' => ['value' => $provider], 'model' => ['value' => $model]] = $resolved;
        if (! array_key_exists($provider, $routedModels)) {
            throw new ResourceOperationException(
                'tasks.copy_turn_model_unoffered',
                "The AI router does not offer provider {$provider} for the {$role->value}.",
                422,
                details: ['role' => $role->value, 'provider' => $resolved['provider'], 'model' => $resolved['model'], 'offered' => $routedModels],
            );
        }
        $models = $routedModels[$provider];
        if (! self::routerOffersModel($provider, $model, $models, $manifestAliases[$provider] ?? [])) {
            throw new ResourceOperationException(
                'tasks.copy_turn_model_unoffered',
                "The AI router does not offer model {$model} on {$provider} for the {$role->value}.",
                422,
                details: ['role' => $role->value, 'provider' => $resolved['provider'], 'model' => $resolved['model'], 'offered' => $models],
            );
        }
    }

    /**
     * Validates the model name the client actually sends to the router. An empty authoritative list offers nothing; Claude aliases
     * map to their exact target model IDs; Antigravity checks the base model `agy` sends.
     *
     * @param  list<string>  $models
     * @param  array<string, string>  $manifestAliases
     */
    private static function routerOffersModel(string $provider, string $model, array $models, array $manifestAliases = []): bool
    {
        if (isset($manifestAliases[$model])) {
            return in_array($manifestAliases[$model], $models, true);
        }
        $aliases = [
            'opus' => 'claude-opus-5-5',
            'opus-5.5' => 'claude-opus-5-5',
            'claude-opus-5.5' => 'claude-opus-5-5',
            'sonnet' => 'claude-sonnet-5-5',
            'sonnet-5.5' => 'claude-sonnet-5-5',
            'claude-sonnet-5.5' => 'claude-sonnet-5-5',
            'haiku' => 'claude-haiku-5-5',
            'haiku-5.5' => 'claude-haiku-5-5',
            'claude-haiku-5.5' => 'claude-haiku-5-5',
            'fable' => 'claude-fable-5-2',
            'fable-5.2' => 'claude-fable-5-2',
            'claude-fable-5.2' => 'claude-fable-5-2',
        ];
        if ($provider === 'claude' && isset($aliases[$model])) {
            return in_array($aliases[$model], $models, true);
        }

        return in_array($model, $models, true);
    }

    /**
     * @param  array<string, string|null>|null  $provided  null checks every role
     * @param  callable(TaskThreadRole): array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}  $resolve
     */
    private static function assertHonoured(?array $provided, string $prefix, callable $resolve): void
    {
        $messages = [];
        foreach (TaskThreadRole::cases() as $role) {
            $set = $provided === null || array_filter(self::Values, static fn (string $value): bool => array_key_exists($prefix.$role->value.'_'.$value, $provided)) !== [];
            $refusal = $set ? self::refusal($role, $resolve($role)) : null;
            if ($refusal !== null) {
                $messages[$prefix.$role->value.'_'.$refusal['value']] = [$refusal['message']];
            }
        }
        if ($messages !== []) {
            throw ValidationException::withMessages($messages);
        }
    }

    /** @param  list<string>  $values */
    private static function listed(array $values): string
    {
        return implode(', ', $values);
    }

    /**
     * @param  callable(string): mixed  $grouped
     * @return array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}}
     */
    private static function resolveFrom(Project $project, TaskThreadRole $role, callable $grouped): array
    {
        $resolved = [];
        foreach (self::Values as $value) {
            $group = $grouped($value);
            $projected = $project->getAttribute('task_'.$role->value.'_'.$value);
            $resolved[$value] = match (true) {
                is_string($group) => ['value' => $group, 'source' => 'group'],
                is_string($projected) => ['value' => $projected, 'source' => 'project'],
                default => ['value' => config()->string('orbit.tasks.copy_agents.'.$role->value.'.'.$value), 'source' => 'gateway'],
            };
        }

        /** @var array{provider: array{value: string, source: string}, model: array{value: string, source: string}, effort: array{value: string, source: string}} $resolved */
        return $resolved;
    }
}
