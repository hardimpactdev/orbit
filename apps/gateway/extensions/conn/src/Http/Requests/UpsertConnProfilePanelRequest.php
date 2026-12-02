<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Requests;

use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\Validator;

/**
 * Validates one synced web panel for `PUT /api/v1/conn/profiles/{profile}/panels/{panel_id}`.
 */
final class UpsertConnProfilePanelRequest extends FormRequest
{
    /** @return array<string, list<mixed>> */
    public function rules(): array
    {
        return ConnProfileSettingsRules::panelFields(idRequired: false, distinctId: false);
    }

    public function withValidator(Validator $validator): void
    {
        $validator->after(function (Validator $validator): void {
            $panelId = $this->route('panel_id');

            if (! is_string($panelId) || preg_match(ConnProfileSettingsRules::PanelId, $panelId) !== 1) {
                $validator->errors()->add('id', 'The panel_id path parameter must be 1 to 48 lowercase letters, digits, or hyphens.');
            } elseif ($this->exists('id') && $this->input('id') !== $panelId) {
                $validator->errors()->add('id', 'The id field must match the panel_id path parameter.');
            }

            $unknown = array_diff(array_keys($this->all()), ConnProfileSettingsRules::PanelKeys);
            if ($unknown !== []) {
                $validator->errors()->add('panel', 'Unknown panel fields: '.implode(', ', $unknown).'.');
            }
        });
    }

    /** @return array<string, mixed> */
    public function panel(string $panelId): array
    {
        return [...$this->validated(), 'id' => $panelId];
    }
}
