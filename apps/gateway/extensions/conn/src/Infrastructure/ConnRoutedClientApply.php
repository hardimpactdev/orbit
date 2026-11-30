<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Infrastructure;

use App\Domain\Instances\InstanceContainer;
use App\Domain\RoutedClients\RoutedClientApply;
use App\Domain\RoutedClients\RoutedClientOutcome;
use App\Domain\RoutedClients\RoutedClientPlan;
use App\Domain\RoutedClients\RoutedClientProfile;
use App\Models\Node;
use App\Models\RoutedClientInstance;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Conn\Domain\T3ServerException;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use SensitiveParameter;

/**
 * Applies an agent Node's client profile through the Conn route contract of ADR 0274
 * (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#conn-route-contract), with the admin session of the Node's
 * registered host Conn Server. A server without the route answers its read with 404: the converge changes nothing.
 */
final readonly class ConnRoutedClientApply implements RoutedClientApply
{
    public const string Path = '/api/settings/provider-instances';

    /** The digest of an instance Orbit owns but has not yet seen applied: no profile's digest matches it, so the next pass writes it. */
    private const string Unapplied = 'unapplied';

    public function ready(Node $node): ?RoutedClientOutcome
    {
        $environment = $this->environment($node);
        if ($environment === null) {
            return RoutedClientOutcome::ConnNotRegistered;
        }

        $read = $this->send($environment, 'provider instances', fn (PendingRequest $request): Response => $request->get($this->endpoint($environment)));
        if ($read->status() === 404) {
            return RoutedClientOutcome::ConnUpdateRequired;
        }

        // Only an authenticated, well-formed answer is ready: a refusal, a server error or another body is not.
        return $read->status() === 200 && self::wellFormed($read) !== null ? null : RoutedClientOutcome::ConnUnreadable;
    }

    /**
     * The Node's registered host Conn Server: the newest host registration when every one of them names one address, so a
     * replacement registered beside a retired row at that address is that server. With several addresses, none is known to be the
     * one Orbit writes to.
     */
    private function environment(Node $node): ?ConnEnvironment
    {
        $hosts = ConnEnvironment::query()->where('node_id', $node->id)->whereNull('instance_id')->orderByDesc('registered_at')->orderByDesc('id')->get();

        return $hosts->pluck('url')->unique()->count() === 1 ? $hosts->first() : null;
    }

    public function registration(Node $node): string
    {
        return ConnEnvironment::query()->where('node_id', $node->id)->whereNull('instance_id')->orderBy('environment_id')->get()
            ->map(static fn (ConnEnvironment $environment): string => $environment->environment_id.'@'.$environment->url.'@'.$environment->registered_at->getTimestamp())->implode(',');
    }

    public function apply(Node $node, RoutedClientProfile $profile, #[SensitiveParameter] string $key): RoutedClientOutcome
    {
        // Any other host registration of the Node, a user's own server, is never written.
        $environment = $this->environment($node);
        if ($environment === null) {
            return RoutedClientOutcome::ConnNotRegistered;
        }
        $read = $this->send($environment, 'provider instances', fn (PendingRequest $request): Response => $request->get($this->endpoint($environment)));
        if ($read->status() === 404) {
            return RoutedClientOutcome::ConnUpdateRequired;
        }
        $owned = RoutedClientInstance::owned($node->id, $environment->environment_id);
        $plan = RoutedClientPlan::for($profile, $this->instances($environment, $read), $owned, hash('sha256', $key));
        if ($plan->mutations !== []) {
            // Ownership of every instance the mutations write is recorded before they are sent, with the digest each held before, or
            // none applied yet for a new one: Conn may apply them and the reply be lost, and the next pass must then own what Orbit
            // created, never take it for a user's. What they apply, such as a rotated key, counts as applied only once the write
            // succeeds, so a write Conn refused is planned again.
            $pending = $owned;
            foreach ($plan->mutations as $mutation) {
                $pending[$mutation['instanceId']] = $owned[$mutation['instanceId']] ?? self::Unapplied;
            }
            DB::transaction(static fn () => RoutedClientInstance::record($node->id, $environment->environment_id, $pending));
            $mutations = self::withKey($plan->mutations, $key);
            $this->instances($environment, $this->send($environment, 'provider instance mutation',
                fn (PendingRequest $request): Response => $request->post($this->endpoint($environment), ['mutations' => $mutations])));
        }
        DB::transaction(static fn () => RoutedClientInstance::record($node->id, $environment->environment_id, $plan->owned));

        // A user's own instances at both the canonical ID and the one beside it leave that provider without a managed instance.
        if ($plan->conflicts !== []) {
            return RoutedClientOutcome::InstanceConflict;
        }

        return $plan->mutations === [] ? RoutedClientOutcome::Unchanged : RoutedClientOutcome::Applied;
    }

    /**
     * The mutations with the Node's key in place of the placeholder (InstanceContainer::ModelKeyValue).
     *
     * @param  list<array<string, mixed>>  $mutations
     * @return list<array<string, mixed>>
     */
    private static function withKey(array $mutations, #[SensitiveParameter] string $key): array
    {
        // Only the fields the plan names from the mapping's own instance take the key, never a field kept from a user's instance; the
        // names themselves are not sent.
        foreach ($mutations as &$mutation) {
            $instance = is_array($mutation['instance'] ?? null) ? $mutation['instance'] : [];
            $secrets = is_array($mutation['secrets'] ?? null) ? $mutation['secrets'] : [];
            $names = is_array($secrets['environment'] ?? null) ? $secrets['environment'] : [];
            if (is_array($instance['environment'] ?? null)) {
                foreach ($instance['environment'] as &$variable) {
                    if (is_array($variable) && in_array($variable['name'] ?? null, $names, true) && ($variable['value'] ?? null) === InstanceContainer::ModelKeyValue) {
                        $variable['value'] = $key;
                    }
                }
                unset($variable);
            }
            foreach (is_array($secrets['config'] ?? null) ? $secrets['config'] : [] as $field) {
                if (is_string($field) && is_array($instance['config'] ?? null) && ($instance['config'][$field] ?? null) === InstanceContainer::ModelKeyValue) {
                    $instance['config'][$field] = $key;
                }
            }
            $mutation = ['operation' => $mutation['operation'], 'instanceId' => $mutation['instanceId'], 'instance' => $instance];
        }
        unset($mutation);

        return $mutations;
    }

    /**
     * The `providerInstances` of an answer when it is the contract's object of instances, each an object; null for anything else, such
     * as a list, an empty list, or an instance that is null.
     *
     * @return array<string, mixed>|null
     */
    private static function wellFormed(Response $response): ?array
    {
        try {
            $body = json_decode($response->body(), false, 512, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            return null;
        }
        $instances = $body instanceof \stdClass ? ($body->providerInstances ?? null) : null;
        if (! $instances instanceof \stdClass) {
            return null;
        }
        foreach (get_object_vars($instances) as $instance) {
            if (! $instance instanceof \stdClass) {
                return null;
            }
        }
        $decoded = json_decode($response->body(), true);

        return is_array($decoded) && is_array($decoded['providerInstances'] ?? null) ? $decoded['providerInstances'] : [];
    }

    /** @return array<string, mixed> */
    private function instances(ConnEnvironment $environment, Response $response): array
    {
        if (! $response->successful()) {
            $reason = $response->json('reason');

            throw T3ServerException::refused($environment->url, 'provider instances', $response->status(), is_string($reason) ? $reason : 'unknown');
        }
        $instances = self::wellFormed($response);
        if ($instances === null) {
            throw T3ServerException::malformed($environment->url, 'provider instances');
        }
        $byId = [];
        foreach ($instances as $id => $instance) {
            $byId[(string) $id] = $instance;
        }

        return $byId;
    }

    /** @param  \Closure(PendingRequest): Response  $send */
    private function send(ConnEnvironment $environment, string $operation, \Closure $send): Response
    {
        try {
            return $send(Http::acceptJson()->connectTimeout(3)->timeout(10)->withToken($environment->admin_session));
        } catch (ConnectionException $exception) {
            throw T3ServerException::unreachable($environment->url, $exception);
        }
    }

    private function endpoint(ConnEnvironment $environment): string
    {
        return rtrim($environment->url, '/').self::Path;
    }
}
