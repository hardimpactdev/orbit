<?php

declare(strict_types=1);

namespace App\Http\Requests\Processes;

use App\Data\Processes\AddProcessData;
use App\Domain\Processes\ProcessPresets;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessTargetType;
use App\Domain\Processes\RequiredMountPaths;
use App\Domain\Processes\VpDevPreset;
use App\Support\ValidatedData;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Foundation\Http\Middleware\ConvertEmptyStringsToNull;
use Illuminate\Foundation\Http\Middleware\TrimStrings;
use Illuminate\Pipeline\Pipeline;
use Illuminate\Validation\Rule;
use Illuminate\Validation\Validator;
use InvalidArgumentException;
use JsonException;
use SensitiveParameter;

class StoreProcessRequest extends FormRequest
{
    /** Rebuild the same input bags that reach validation on the public route. */
    public static function forQualification(string $path, string $method, string $query, string $contentType, #[SensitiveParameter] string $body): static
    {
        $parameters = [];
        if (strtolower(trim(explode(';', $contentType, 2)[0])) === 'application/x-www-form-urlencoded') {
            parse_str($body, $parameters);
        }
        $request = static::create($path.'?'.$query, $method, $parameters, server: [
            'CONTENT_TYPE' => $contentType,
            'HTTP_ACCEPT' => 'application/json',
        ], content: $body);
        app(Pipeline::class)->send($request)->through([TrimStrings::class, ConvertEmptyStringsToNull::class])->thenReturn();
        $request->setContainer(app());

        return $request;
    }

    /** @return array<string, list<mixed>> */
    public function rules(): array
    {
        return [
            'target_type' => ['required', Rule::enum(ProcessTargetType::class)],
            'target_id' => ['required', 'integer', 'min:1'],
            'name' => [
                'required',
                'string',
                'max:63',
                'regex:/\A[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\z/D',
            ],
            'preset' => ['sometimes', Rule::in(ProcessPresets::names())],
            'user' => [
                'sometimes',
                'required',
                'missing_unless:target_type,node',
                'missing_unless:runtime,systemd',
                'missing_with:preset',
                'string',
                'max:32',
                'regex:/\A[a-z_][a-z0-9_-]{0,31}\z/D',
                Rule::notIn(['root']),
            ],
            'runtime' => [$this->has('preset') ? 'missing' : 'required', Rule::enum(ProcessRuntime::class)],
            'command' => [$this->has('preset') ? 'missing' : 'required', 'array', 'min:1', 'max:64'],
            'command.*' => ['string', 'max:4096', 'not_regex:/[\x00\r\n]/'],
            'image' => [
                'required_if:runtime,docker',
                'prohibited_unless:runtime,docker',
                'nullable',
                'string',
                'max:255',
                'regex:/\A[A-Za-z0-9][A-Za-z0-9._\/:@-]*\z/D',
                'not_regex:/[\s\x00-\x1F]/',
            ],
            'working_directory' => [
                'sometimes',
                'nullable',
                'string',
                'max:4096',
                'regex:/\A\/(?!.*(?:^|\/)\.\.(?:\/|$))[^\x00\r\n]*\z/D',
            ],
            'environment' => ['sometimes', 'prohibited_unless:runtime,docker', 'array', 'max:100'],
            'environment.*' => ['string', 'max:4096', 'not_regex:/[\x00\r\n]/'],
            'ports' => ['sometimes', 'prohibited_unless:runtime,docker', 'array', 'max:100'],
            'ports.*' => [
                'string',
                'regex:/\A(?:(?:\d{1,3}\.){3}\d{1,3}:)?\d{1,5}:\d{1,5}(?:\/(?:tcp|udp))?\z/D',
            ],
            'volumes' => ['sometimes', 'prohibited_unless:runtime,docker', 'array', 'max:100'],
            'volumes.*' => ['array:source,target,read_only'],
            'volumes.*.source' => [
                'required',
                'string',
                'max:4096',
                'regex:/\A(?:\/[A-Za-z0-9._\/ -]+|[A-Za-z0-9][A-Za-z0-9_.-]*)\z/D',
            ],
            'volumes.*.target' => [
                'required',
                'string',
                'max:4096',
                'regex:/\A\/[A-Za-z0-9._\/ -]*\z/D',
            ],
            'volumes.*.read_only' => ['sometimes', 'boolean'],
            'restart_policy' => [
                'sometimes',
                Rule::in(['never', 'on-failure', 'always', 'unless-stopped']),
            ],
            'required_mount_paths' => ['sometimes', 'array', 'list', 'max:64', 'prohibited_unless:runtime,systemd'],
            'required_mount_paths.*' => ['required', 'string'],
            'start' => ['sometimes', 'boolean'],
            'keep_alive' => ['sometimes', 'boolean'],
            'restart_on_deploy' => ['sometimes', 'boolean'],
        ];
    }

    /** @return array<array-key, mixed> */
    public function validationData(): array
    {
        $data = parent::validationData();
        if (! $this->isJson()) {
            return $data;
        }
        try {
            $payload = json_decode($this->getContent(), associative: true, flags: JSON_THROW_ON_ERROR);
        } catch (JsonException) {
            return $data;
        }
        if (is_array($payload)) {
            foreach (['user', 'environment', 'required_mount_paths'] as $field) {
                if (array_key_exists($field, $payload)) {
                    $data[$field] = $payload[$field];
                }
            }
        }

        return $data;
    }

    /** @return list<callable(Validator): void> */
    public function after(): array
    {
        return [
            function (#[SensitiveParameter] Validator $validator): void {
                if ($this->has('preset')) {
                    foreach (['runtime', 'command', 'image', 'working_directory', 'environment', 'ports', 'volumes', 'required_mount_paths'] as $field) {
                        if ($this->exists($field)) {
                            $validator->errors()->add($field, 'The preset owns this configuration.');
                        }
                    }
                    if ($this->input('target_type') !== 'instance') {
                        $validator->errors()->add('target_type', 'The preset requires an Instance.');
                    }
                }
                $this->validateSystemdExecutable($validator);
                $this->validateEnvironmentNames($validator);
                $this->validatePorts($validator);
                if ($this->exists('required_mount_paths')) {
                    if (! $this->isJson()) {
                        $validator->errors()->add('required_mount_paths', 'Send literal mount paths in a JSON request.');
                    }
                    try {
                        RequiredMountPaths::parse($validator->getData()['required_mount_paths'] ?? null);
                    } catch (InvalidArgumentException $error) {
                        $validator->errors()->add('required_mount_paths', $error->getMessage());
                    }
                }
            },
        ];
    }

    public function payload(): AddProcessData
    {
        $validated = $this->validated();
        $command = isset($validated['preset'])
            ? ProcessPresets::command($this->string('preset')->toString())
            : ValidatedData::stringList(array_values(is_array($validated['command'] ?? null)
                ? $validated['command']
                : []));
        $environment = is_array($validated['environment'] ?? null)
            ? ValidatedData::stringMap($validated['environment'])
            : [];
        $ports = is_array($validated['ports'] ?? null)
            ? ValidatedData::stringList(array_values($validated['ports']))
            : [];
        $volumes = $this->volumes($validated['volumes'] ?? []);

        return new AddProcessData(
            targetType: ProcessTargetType::from($this->string('target_type')->toString()),
            targetId: $this->integer('target_id'),
            name: $this->string('name')->toString(),
            runtime: isset($validated['preset']) ? ProcessRuntime::Systemd : ProcessRuntime::from($this->string('runtime')->toString()),
            command: $command,
            image: is_string($validated['image'] ?? null) ? $validated['image'] : null,
            workingDirectory: is_string($validated['working_directory'] ?? null)
                ? $validated['working_directory']
                : null,
            environment: $environment,
            ports: $ports,
            volumes: $volumes,
            restartPolicy: is_string($validated['restart_policy'] ?? null)
                ? $validated['restart_policy']
                : (isset($validated['preset']) ? VpDevPreset::RestartPolicy : 'never'),
            start: ($validated['start'] ?? false) === true,
            keepAlive: ($validated['keep_alive'] ?? false) === true,
            restartOnDeploy: ($validated['restart_on_deploy'] ?? true) === true,
            preset: isset($validated['preset']) ? $this->string('preset')->toString() : null,
            user: is_string($validated['user'] ?? null) ? $validated['user'] : null,
            requiredMountPaths: RequiredMountPaths::parse($validated['required_mount_paths'] ?? []),
        );
    }

    private function validateSystemdExecutable(#[SensitiveParameter] Validator $validator): void
    {
        if ($this->input('runtime') !== ProcessRuntime::Systemd->value) {
            return;
        }

        $executable = $this->input('command.0');

        if (is_string($executable) && str_starts_with($executable, '/')) {
            return;
        }

        $validator->errors()->add('command.0', 'The systemd executable must be an absolute path.');
    }

    private function validateEnvironmentNames(#[SensitiveParameter] Validator $validator): void
    {
        $environment = $this->input('environment');

        if (! is_array($environment)) {
            return;
        }

        foreach (array_keys($environment) as $name) {
            if (is_string($name) && preg_match('/\A[A-Za-z_][A-Za-z0-9_]*\z/D', $name) === 1) {
                continue;
            }

            foreach ($validator->errors()->keys() as $field) {
                if (! str_starts_with($field, 'environment.')) {
                    continue;
                }

                $validator->errors()->forget($field);
            }

            $validator->errors()->add(
                'environment',
                'The environment contains an invalid variable name.',
            );

            return;
        }
    }

    private function validatePorts(#[SensitiveParameter] Validator $validator): void
    {
        $ports = $this->input('ports');

        if (! is_array($ports)) {
            return;
        }

        foreach ($ports as $index => $port) {
            if (! is_string($port)) {
                continue;
            }

            $withoutProtocol = explode('/', $port, limit: 2)[0];
            $segments = explode(':', $withoutProtocol);
            $numericPorts = array_slice($segments, -2);
            $valid = count($numericPorts) === 2;

            foreach ($numericPorts as $numericPort) {
                $number = filter_var($numericPort, FILTER_VALIDATE_INT);
                $valid = $valid && is_int($number) && $number >= 1 && $number <= 65_535;
            }

            if ($valid) {
                continue;
            }

            $validator->errors()->add("ports.{$index}", 'Published ports must be between 1 and 65535.');
        }
    }

    /**
     * @return list<array{source: string, target: string, read_only: bool}>
     */
    private function volumes(mixed $value): array
    {
        if (! is_array($value)) {
            return [];
        }

        $volumes = [];

        foreach ($value as $volume) {
            if (! is_array($volume)) {
                continue;
            }

            if (! is_string($volume['source'] ?? null) || ! is_string($volume['target'] ?? null)) {
                continue;
            }

            $volumes[] = [
                'source' => $volume['source'],
                'target' => $volume['target'],
                'read_only' => in_array($volume['read_only'] ?? false, [true, 1, '1'], strict: true),
            ];
        }

        return $volumes;
    }
}
