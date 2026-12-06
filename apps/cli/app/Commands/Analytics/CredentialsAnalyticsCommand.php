<?php

declare(strict_types=1);

namespace App\Commands\Analytics;

use App\Commands\GatewayCommand;
use App\Repositories\GatewayConfigRepository;
use App\Services\GatewayConnectorFactory;
use App\Support\Console\ConsoleWriter;
use App\Support\Console\StandardInputReader;
use Laravel\Prompts\PasswordPrompt;
use Orbit\Sdk\Requests\Analytics\SetAnalyticsCredentialsRequest;
use Orbit\Sdk\Requests\Analytics\ShowAnalyticsCredentialsRequest;
use Orbit\Sdk\Requests\Analytics\UnsetAnalyticsCredentialsRequest;
use Orbit\Sdk\Responses\Analytics\AnalyticsCredentialsResponse;
use SensitiveParameter;

final class CredentialsAnalyticsCommand extends GatewayCommand
{
    #[\Override]
    protected $signature = 'analytics:credentials
        {--set : Store a Plausible credential}
        {--api-key= : Supply a Stats API key (use stdin or a prompt to keep it out of argv)}
        {--management-email : Read the Plausible management email from stdin or a prompt}
        {--management-password : Read the Plausible management password from stdin or a prompt}
        {--plugins-domain= : Read the Plugins token for this site domain from stdin or a prompt}
        {--unset : Clear the stored key}
        {--json : Return machine-readable JSON}';

    #[\Override]
    protected $description = 'Store Plausible credentials, check Stats API key status, or clear the key.';

    public function handle(GatewayConfigRepository $repository, GatewayConnectorFactory $factory, StandardInputReader $input): int
    {
        $set = $this->option('set') === true;
        $unset = $this->option('unset') === true;

        if ($set && $unset) {
            return $this->renderGatewayFailure(
                'analytics.credentials_conflict',
                'Use --set or --unset, not both.',
            );
        }

        $selected = array_filter([
            'api_key' => $this->input->hasParameterOption('--api-key', true),
            'management_email' => $this->option('management-email') === true,
            'management_password' => $this->option('management-password') === true,
            'plugins_token' => $this->input->hasParameterOption('--plugins-domain', true),
        ]);
        if (count($selected) > 1 || (! $set && $selected !== [])) {
            return $this->renderGatewayFailure(
                'analytics.credentials_conflict',
                'Choose one credential to store with --set.',
            );
        }

        $field = array_key_first($selected) ?? 'api_key';
        $domain = $this->stringOption('plugins-domain');
        if ($field === 'plugins_token' && ($domain === null || trim($domain) === '')) {
            return $this->renderGatewayFailure('analytics.plugins_domain_required', 'Supply the Plausible site domain with --plugins-domain.');
        }

        $connector = $this->gatewayConnector($repository, $factory);

        if ($connector === null) {
            return self::FAILURE;
        }

        if ($unset) {
            $response = $this->sendWithProgress(
                $connector,
                new UnsetAnalyticsCredentialsRequest,
                AnalyticsCredentialsResponse::class,
                ['Clear analytics credentials', 'Clearing the Stats API key', 'Cleared the Stats API key'],
            );

            return $this->render($response, 'The Plausible Stats API key was cleared.');
        }

        if ($set) {
            $value = $this->credentialValue($input, $field);
            if ($value === null || $value === '') {
                return $this->renderGatewayFailure(
                    $field === 'api_key' ? 'analytics.api_key_invalid' : 'analytics.credential_required',
                    'Pipe the credential on standard input, or enter it at the terminal prompt.',
                    details: ['field' => $field],
                );
            }
            if ($field === 'api_key' && ! $this->validKey($value)) {
                return self::FAILURE;
            }

            $request = match ($field) {
                'management_email' => new SetAnalyticsCredentialsRequest(managementEmail: $value),
                'management_password' => new SetAnalyticsCredentialsRequest(managementPassword: $value),
                'plugins_token' => new SetAnalyticsCredentialsRequest(pluginsDomain: $domain, pluginsToken: $value),
                default => new SetAnalyticsCredentialsRequest(apiKey: $value),
            };

            $response = $this->sendWithProgress(
                $connector,
                $request,
                AnalyticsCredentialsResponse::class,
                ['Store analytics credentials', 'Storing the credential', 'Stored the credential'],
            );

            return $this->render(
                $response,
                $field === 'api_key' ? 'The Plausible Stats API key is stored.' : 'The Plausible credential is stored.',
            );
        }

        $response = $this->sendWithProgress(
            $connector,
            new ShowAnalyticsCredentialsRequest,
            AnalyticsCredentialsResponse::class,
            ['Show analytics credentials', 'Loading credential status', 'Loaded credential status'],
        );

        return $this->render(
            $response,
            $response instanceof AnalyticsCredentialsResponse && $response->configured
                ? 'A Plausible Stats API key is stored.'
                : 'No Plausible Stats API key is stored.',
        );
    }

    private function credentialValue(StandardInputReader $input, string $field): ?string
    {
        if ($field === 'api_key' && ($key = $this->stringOption('api-key')) !== null) {
            return $key;
        }

        if (! $input->isTerminal()) {
            return rtrim($input->read(), "\r\n");
        }

        if (! $this->consoleMode()->mayPrompt) {
            return null;
        }

        $label = match ($field) {
            'management_email' => 'Plausible management email',
            'management_password' => 'Plausible management password',
            'plugins_token' => 'Plausible Plugins token',
            default => 'Plausible Stats API key',
        };
        $value = $this->commandPrompts()->run(fn (): PasswordPrompt => new PasswordPrompt($label, required: true));

        return is_string($value) ? $value : null;
    }

    private function validKey(#[SensitiveParameter] string $key): bool
    {
        if (strlen($key) < 8 || strlen($key) > 512 || preg_match('/[\x00-\x1F\x7F]/', $key) === 1) {
            $this->renderGatewayFailure(
                'analytics.api_key_invalid',
                'A Stats API key is 8 to 512 characters with no control characters.',
                details: ['field' => 'api_key'],
            );

            return false;
        }

        return true;
    }

    private function render(?AnalyticsCredentialsResponse $response, string $title): int
    {
        if (! $response instanceof AnalyticsCredentialsResponse) {
            return self::FAILURE;
        }

        if ($this->option('json') === true) {
            $this->writeJson($response->toArray());

            return self::SUCCESS;
        }

        ConsoleWriter::write($this->output, $this->humanRenderer()->detail($title, [
            'Stats API key stored' => $response->configured ? 'yes' : 'no',
            'Driver' => $response->driver,
            'Request ID' => $response->requestId,
        ]));

        return self::SUCCESS;
    }
}
