<?php

declare(strict_types=1);

namespace App\Actions\Analytics;

use App\Data\Analytics\AnalyticsCredentialsData;
use App\Domain\Analytics\AnalyticsPlausibleCredentials;
use App\Domain\Analytics\AnalyticsStatsDriver;
use App\Domain\Analytics\AnalyticsStatsKeyStore;
use App\Domain\Routes\RouteDomain;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

final readonly class SetAnalyticsCredentialsAction
{
    public function __construct(
        private AnalyticsStatsKeyStore $keys,
        private AnalyticsStatsDriver $driver,
        private SettingRepository $settings,
    ) {}

    /** @param array<string, string> $credentials */
    public function execute(#[SensitiveParameter] array $credentials): AnalyticsCredentialsData
    {
        return DB::transaction(function () use ($credentials): AnalyticsCredentialsData {
            $scope = new SettingScope(SettingScopeType::Gateway);
            if (isset($credentials['api_key'])) {
                $this->keys->put($credentials['api_key']);
            }

            $settingKeys = [
                'management_email' => AnalyticsPlausibleCredentials::ManagementEmail,
                'management_password' => AnalyticsPlausibleCredentials::ManagementPassword,
            ];
            if (isset($credentials['plugins_domain'])) {
                $settingKeys['plugins_token'] = AnalyticsPlausibleCredentials::PluginsPrefix.RouteDomain::normalize($credentials['plugins_domain']);
            }

            foreach ($settingKeys as $field => $key) {
                if (isset($credentials[$field])) {
                    $this->settings->put($scope, $key, $credentials[$field], SettingValueProtection::Secret);
                }
            }

            return new AnalyticsCredentialsData(
                configured: $this->keys->configured(),
                driver: $this->driver->name(),
            );
        });
    }
}
