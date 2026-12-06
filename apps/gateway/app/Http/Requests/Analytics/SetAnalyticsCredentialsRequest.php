<?php

declare(strict_types=1);

namespace App\Http\Requests\Analytics;

use App\Domain\Routes\RouteDomain;
use App\Http\Requests\TopLevelJsonObjectInspector;
use App\Support\ValidatedData;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\ValidationException;
use Illuminate\Validation\Validator;
use UnexpectedValueException;

final class SetAnalyticsCredentialsRequest extends FormRequest
{
    /** @return array<string, list<mixed>> */
    public function rules(): array
    {
        return [
            'api_key' => ['sometimes', 'required', 'string', 'min:8', 'max:512'],
            'management_email' => ['sometimes', 'required', 'string', 'email', 'max:254'],
            'management_password' => ['sometimes', 'required', 'string', 'max:4096', 'regex:/\A[^\x00]{1,4096}\z/D'],
            'plugins_domain' => ['sometimes', 'required', 'string', 'max:253'],
            'plugins_token' => ['sometimes', 'required', 'string', 'max:4096', 'regex:/\A[\x21-\x7e]+\z/D'],
        ];
    }

    /** @return array<string, mixed> */
    public function validationData(): array
    {
        try {
            return app(TopLevelJsonObjectInspector::class)->inspect($this->getContent(), array_keys($this->rules()));
        } catch (UnexpectedValueException $exception) {
            throw ValidationException::withMessages(['body' => [$exception->getMessage()]]);
        }
    }

    /** @return list<callable(Validator): void> */
    public function after(): array
    {
        return [static function (Validator $validator): void {
            if ($validator->errors()->isNotEmpty()) {
                return;
            }

            $data = $validator->getData();
            $domain = $data['plugins_domain'] ?? null;

            if ($data === []) {
                $validator->errors()->add('body', 'Supply at least one credential.');
            }
            if (isset($data['plugins_token']) && $domain === null) {
                $validator->errors()->add('plugins_domain', 'A Plugins token requires its site domain.');
            }
            if (is_string($domain)) {
                if (! isset($data['plugins_token'])) {
                    $validator->errors()->add('plugins_token', 'A site domain requires a Plugins token.');
                }
                if (! RouteDomain::isValid($domain) || filter_var(trim($domain), FILTER_VALIDATE_IP) !== false) {
                    $validator->errors()->add('plugins_domain', 'The site domain must be a DNS name without a scheme or path.');
                }
            }
        }];
    }

    /** @return array<string, string> */
    public function credentials(): array
    {
        return ValidatedData::stringMap($this->validated());
    }
}
