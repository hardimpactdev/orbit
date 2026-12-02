<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Requests;

use Illuminate\Foundation\Http\FormRequest;

final class UpsertConnProfilePanelRequest extends FormRequest
{
    /** @return array<string, list<string>> */
    public function rules(): array
    {
        return ['item' => ['required', 'array']];
    }

    /** @return array<string, mixed> */
    public function panel(): array
    {
        return ConnPanelRules::item(data_get(json_decode($this->getContent()), 'item'), 'item');
    }
}
