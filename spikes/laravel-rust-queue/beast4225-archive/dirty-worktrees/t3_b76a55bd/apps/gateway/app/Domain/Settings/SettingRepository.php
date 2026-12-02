<?php

declare(strict_types=1);

namespace App\Domain\Settings;

use App\Models\Setting;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Facades\Crypt;

final readonly class SettingRepository
{
    public function put(
        SettingScope $scope,
        string $key,
        ?string $value,
        SettingValueProtection $protection = SettingValueProtection::Plain,
    ): Setting {
        $secret = match ($protection) {
            SettingValueProtection::Plain => false,
            SettingValueProtection::Secret => true,
        };

        return Setting::query()->updateOrCreate(
            [
                'scope_type' => $scope->type->value,
                'scope_id' => $scope->id,
                'key' => $key,
            ],
            [
                'value' => $secret && $value !== null ? Crypt::encryptString($value) : $value,
                'is_secret' => $secret,
            ],
        );
    }

    public function get(SettingScope $scope, string $key): ?string
    {
        return $this->value($this->row($scope, $key)->first());
    }

    /** @return array{value: ?string, plain_text: bool} */
    public function getWithSqliteStorage(SettingScope $scope, string $key): array
    {
        $setting = $this->row($scope, $key)->select('*')
            ->selectRaw('typeof(value) as value_storage, typeof(is_secret) as protection_storage')->first();

        return [
            'value' => $this->value($setting),
            'plain_text' => $setting !== null && $setting->getAttribute('value_storage') === 'text'
                && $setting->getAttribute('protection_storage') === 'integer' && $setting->getRawOriginal('is_secret') === 0,
        ];
    }

    /** @return Builder<Setting> */
    private function row(SettingScope $scope, string $key): Builder
    {
        return Setting::query()->where('scope_type', $scope->type->value)->where('scope_id', $scope->id)->where('key', $key);
    }

    private function value(?Setting $setting): ?string
    {
        if ($setting === null || $setting->value === null) {
            return null;
        }

        return $setting->is_secret
            ? Crypt::decryptString($setting->value)
            : $setting->value;
    }

    public function delete(SettingScope $scope, string $key): bool
    {
        $deleted = Setting::query()
            ->where('scope_type', $scope->type->value)
            ->where('scope_id', $scope->id)
            ->where('key', $key)
            ->toBase()
            ->delete();

        return $deleted > 0;
    }
}
