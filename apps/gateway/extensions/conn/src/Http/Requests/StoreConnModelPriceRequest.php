<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Requests;

use Carbon\CarbonImmutable;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\Validator;

/**
 * Validates an append-only model price entry (`POST /api/v1/conn/model-prices`).
 *
 * `effective_from` must be a valid calendar ISO-8601 timestamp with an explicit UTC offset (`Z` or `±HH:MM`)
 * and is normalized to UTC microsecond precision on storage.
 */
final class StoreConnModelPriceRequest extends FormRequest
{
    private const string IsoPattern = '/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,6}))?(Z|([+-])(\d{2}):(\d{2}))$/';

    public function authorize(): bool
    {
        return true;
    }

    /** @return array<string, mixed> */
    public function rules(): array
    {
        return [
            'model' => ['required', 'string', 'max:255'],
            'effective_from' => ['required', 'string', 'regex:'.self::IsoPattern],
            'input' => ['required', 'numeric', 'min:0'],
            'cached_input' => ['required', 'numeric', 'min:0'],
            'cache_creation' => ['required', 'numeric', 'min:0'],
            'output' => ['required', 'numeric', 'min:0'],
            'source_url' => ['nullable', 'string', 'url:http,https', 'max:2048'],
        ];
    }

    public function withValidator(Validator $validator): void
    {
        $validator->after(function (Validator $validator): void {
            if ($validator->errors()->has('effective_from')) {
                return;
            }
            $raw = $this->input('effective_from');
            if (! is_string($raw) || preg_match(self::IsoPattern, $raw, $m) !== 1) {
                return;
            }
            $year = (int) $m[1];
            $month = (int) $m[2];
            $day = (int) $m[3];
            $hour = (int) $m[4];
            $minute = (int) $m[5];
            $second = (int) $m[6];
            $offsetValid = $m[8] === 'Z' || ((int) ($m[10] ?? 0) <= 23 && (int) ($m[11] ?? 0) <= 59);
            if (! checkdate($month, $day, $year) || $hour > 23 || $minute > 59 || $second > 59 || ! $offsetValid) {
                $validator->errors()->add('effective_from', 'The effective_from field must be a valid calendar ISO-8601 timestamp with an explicit offset.');
            }
        });
    }

    /**
     * @return array{model: string, effective_from: CarbonImmutable, input: float, cached_input: float, cache_creation: float, output: float, source_url: ?string}
     */
    public function payload(): array
    {
        $sourceUrl = $this->string('source_url')->trim()->toString();

        return [
            'model' => $this->string('model')->trim()->toString(),
            'effective_from' => CarbonImmutable::parse($this->string('effective_from')->toString())->utc(),
            'input' => $this->float('input'),
            'cached_input' => $this->float('cached_input'),
            'cache_creation' => $this->float('cache_creation'),
            'output' => $this->float('output'),
            'source_url' => $sourceUrl !== '' ? $sourceUrl : null,
        ];
    }
}
