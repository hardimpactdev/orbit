<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Requests;

use Closure;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\ValidationException;
use Illuminate\Validation\Validator;
use Orbit\Extensions\Conn\Data\PatchConnProfileSettingsData;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use stdClass;

/**
 * Changes some sections of a settings document, each with the version the client last read:
 *
 *     {"sections": {"appearance": {"version": 3, "value": {...}}, "devices.iphone": {"version": 0, "value": null}}}
 *
 * A section is `workspaces`, `appearance`, `attachedThreads`, `sidebarHiddenThreads`, or `devices.<type>`. A null
 * value removes any section but `workspaces` and `sidebarHiddenThreads`, which it empties; an empty string is refused,
 * so a client bug cannot clear a section. A section with
 * no recorded version, including one written before sections had versions, is at version 0. The rules
 * of each section are in {@see ConnProfileSettingsRules}.
 *
 * Laravel reads a dot as nesting, so `devices.iphone` cannot be a rule key. {@see self::validationData()}
 * nests it under `devices`, and an error names the field as `sections.devices.iphone.value.values`.
 */
final class PatchConnProfileSettingsRequest extends FormRequest
{
    /** @return array<string, list<mixed>> */
    public function rules(): array
    {
        $rules = ['sections' => ['bail', $this->knownSections(...), 'required', 'array', 'min:1']];

        $sent = $this->sentSections();

        foreach ($this->sections() as $section => $change) {
            $path = "sections.{$section}";
            $raw = $sent[$section] ?? null;
            $sentNull = $raw instanceof stdClass && property_exists($raw, 'value') && $raw->value === null;
            $value = array_key_exists('value', $change) && $change['value'] === null && ! $sentNull
                ? ["{$path}.value" => [self::refuseBlank(...)]]
                : ConnProfileSettingsRules::forSection($section, "{$path}.value", $change['value'] ?? null, nullable: true);
            array_unshift($value["{$path}.value"], 'present');

            if (ConnProfileSections::isThreadSet($section) && $raw instanceof stdClass && ($raw->value ?? null) instanceof stdClass && ($raw->value->threads ?? null) instanceof stdClass) {
                $value["{$path}.value.threads"][] = self::refuseObject(...);
            }

            $rules += [
                $path => ['array:version,value'],
                "{$path}.version" => ['required', 'integer:strict', 'min:0'],
                ...$value,
            ];
        }

        return $rules;
    }

    /**
     * The request with each `devices.<type>` section nested under `devices`. A name that is not a section
     * is dropped here, after {@see self::knownSections()} refused it.
     *
     * @return array<string, mixed>
     */
    #[\Override]
    public function validationData(): array
    {
        $data = parent::validationData();
        $sections = $data['sections'] ?? null;

        if (! is_array($sections)) {
            return $data;
        }

        $nested = [];

        foreach ($sections as $name => $change) {
            $type = is_string($name) ? ConnProfileSections::deviceType($name) : null;

            if ($type !== null) {
                $nested['devices'][$type] = $change;
            } elseif ($name === ConnProfileSections::Panels) {
                // Validate the JSON body before input middleware trims panel strings.
                $nested[$name] = data_get(json_decode($this->getContent(), true), 'sections.panels');
            } elseif (in_array($name, ConnProfileSections::Named, true)) {
                $nested[$name] = $change;
            }
        }

        return [...$data, 'sections' => $nested];
    }

    public function withValidator(Validator $validator): void
    {
        $validator->after(function (Validator $validator): void {
            if ($validator->errors()->isNotEmpty()) {
                return;
            }

            foreach ($this->sections() as $section => $change) {
                $value = $section === ConnProfileSections::Panels ? data_get($this->sentSections(), 'panels.value') : ($change['value'] ?? null);
                ConnProfileSettingsRules::checkSize($validator, $section, 'sections.'.$section.'.value', $value);
            }

            $devices = array_filter(array_keys($this->sections()), static fn (string $section): bool => ConnProfileSections::deviceType($section) !== null);

            if (count($devices) > ConnProfileSections::MaxDeviceTypes) {
                $validator->errors()->add('sections', 'A request changes at most '.ConnProfileSections::MaxDeviceTypes.' device types.');
            }
        });
    }

    public function payload(): PatchConnProfileSettingsData
    {
        $versions = [];
        $values = [];

        foreach ($this->sections() as $section => $change) {
            $versions[$section] = is_int($change['version'] ?? null) ? $change['version'] : 0;
            $values[$section] = $change['value'] ?? null;
        }

        if (isset($values[ConnProfileSections::Panels])) {
            $rawItems = data_get($this->sentSections(), 'panels.value.items');
            if (! is_array($rawItems)) {
                throw ValidationException::withMessages(['sections.panels.value.items' => 'Panel items must be a JSON list.']);
            }
            $items = [];
            foreach ($rawItems as $index => $item) {
                $items[] = ConnPanelRules::item($item, "sections.panels.value.items.{$index}");
            }
            $values[ConnProfileSections::Panels] = ['schema' => ConnProfileSections::PanelsSchema, 'items' => $items];
        }

        return new PatchConnProfileSettingsData(versions: $versions, values: $values);
    }

    /**
     * The sections of the request by flat name, as `workspaces`, `appearance`, `attachedThreads`, `sidebarHiddenThreads`, or `devices.<type>`, with
     * the validated change of each. Names that are not sections are left out.
     *
     * @return array<string, array<mixed>>
     */
    private function sections(): array
    {
        $nested = $this->validationData()['sections'] ?? null;
        $flat = [];

        if (! is_array($nested)) {
            return $flat;
        }

        foreach ($nested as $name => $change) {
            if ($name === 'devices' && is_array($change)) {
                foreach ($change as $type => $deviceChange) {
                    $flat[ConnProfileSections::device((string) $type)] = is_array($deviceChange) ? $deviceChange : [];
                }
            } elseif (in_array($name, ConnProfileSections::Named, true)) {
                $flat[(string) $name] = is_array($change) ? $change : [];
            }
        }

        return $flat;
    }

    /**
     * The sent sections by name as the raw JSON body holds them, with JSON objects kept as objects. The request stack
     * turns a blank string, also one of Unicode spaces, into null, and the decoder turns `{}` into `[]`. Only the raw
     * body tells a sent null from a blank string, and an empty object from an empty list.
     *
     * @return array<string, mixed>
     */
    private function sentSections(): array
    {
        $body = json_decode($this->getContent());
        $sections = $body instanceof stdClass ? ($body->sections ?? null) : null;

        return $sections instanceof stdClass ? get_object_vars($sections) : [];
    }

    /** A value that is null in the input but was not a JSON null: a blank string, which must not remove a section. */
    private static function refuseBlank(string $attribute, mixed $value, Closure $fail): void
    {
        $fail("The {$attribute} field must not be an empty string. Send null to remove the section.");
    }

    /** A thread set's `threads` sent as a JSON object, such as `{}`, which the decoder would turn into an empty list. */
    private static function refuseObject(string $attribute, mixed $value, Closure $fail): void
    {
        $fail("The {$attribute} field must be a list.");
    }

    /** Refuses a section name that Conn does not know, such as `theme`, `devices`, or `devices.Phone`. */
    private function knownSections(string $attribute, mixed $value, Closure $fail): void
    {
        $sent = $this->input('sections');

        if (! is_array($sent)) {
            return;
        }

        $unknown = [];

        foreach (array_keys($sent) as $name) {
            if (! ConnProfileSections::isKnown((string) $name)) {
                $unknown[] = (string) $name;
            }
        }

        if ($unknown !== []) {
            $fail('Unknown section: '.implode(', ', $unknown).'. A section is workspaces, appearance, attachedThreads, sidebarHiddenThreads, panels, or devices.<type>.');
        }
    }
}
