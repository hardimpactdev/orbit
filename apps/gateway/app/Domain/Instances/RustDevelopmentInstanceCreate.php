<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\Environment\DevelopmentCreateEnvironment;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;

/** Captures a same-Node, non-web, ordinary development seed for the Rust receipt worker. */
final readonly class RustDevelopmentInstanceCreate
{
    private const string Kind = 'instance.create';

    public function __construct(private RustEngineWorker $worker, private RustReceiptPlan $receipts,
        private InstanceCreateEngineFlow $stock, private MachineBus $bus, private LeafCertificateSigner $ca) {}

    /** @param array<string,mixed> $input
     * @return array{input:array<string,mixed>,steps:array<string,array<string,mixed>>}|null
     */
    public function capture(Instance $target, Instance $source, array $input): ?array
    {
        if (! RustInstanceAdmission::selected('instance:create')
            || ! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || ! $this->worker->supportsLocalPlan(self::Kind.'.r1')
            || $target->task_workspace_owner_id !== null || $target->node_id !== $source->node_id
            || $source->runtime()->value('seed_composable') !== true
            || isset($input['route_id']) || isset($input['branch_selection'])) {
            return null;
        }
        $direct = ValidatedData::object($input['direct_provisioning'] ?? []);
        $container = ValidatedData::object($direct['container'] ?? []);
        $clone = ValidatedData::object($container['clone'] ?? []);
        if ($clone === [] || ($direct['already_active'] ?? true) !== false
            || $container['project'] !== 'orbit-instances' || isset($container['inner_volume']) || isset($clone['ci_hold'])
            || ($clone['fleet'] ?? false) || ($container['processes'] ?? []) !== [] || ($container['node_services'] ?? []) !== []
            || ($input['route_id'] ?? null) !== null || isset($direct['server_database']) || isset($direct['server_valkey'])
            || ($direct['database'] ?? null) !== null || ! is_string($container['repository'] ?? null)
            || ! str_starts_with($container['repository'], 'https://')) {
            return null;
        }

        $draft = (new Operation)->forceFill(['kind' => self::Kind, 'target_type' => 'instance',
            'target_id' => $target->id, 'node_id' => $target->node_id, 'input' => $input]);
        [$items, $material] = $this->prepare($draft, $target, $container, $clone);
        $account = ValidatedData::object($container['app_account']);
        $intent = ['node_id' => $target->node_id, 'seed' => ['services_digest' => InstanceContainer::servicesDigest($container),
            'app_account' => ValidatedData::string($account['path']),
            'app_account_digest' => hash('sha256', ValidatedData::string($account['content']))], 'prepare' => $items,
            'bundle' => '/var/lib/orbit/app-instance-sources/'.$target->id.'/source.bundle',
            'seal_to' => ExecutorOrderSigner::fromConfig()->sealRecipient()];
        $input['rust_create'] = $intent;
        $steps = $this->steps($input);
        if ($steps === null) {
            return null;
        }
        foreach ($material as $digest => $bytes) {
            if ($this->bus->putContent($target->node_id, $bytes)['sha256'] !== $digest) {
                throw self::unavailable();
            }
        }
        $environment = app(DevelopmentCreateEnvironment::class)->content($target);
        $input['rust_create']['environment_sha256'] = $this->bus->putContent($target->node_id, $environment)['sha256'];

        return ['input' => $input, 'steps' => $steps];
    }

    /** @param array<string,mixed> $container
     * @param  array<string,mixed>  $clone
     * @return array{0:list<array<string,mixed>>,1:array<string,string>}
     */
    private function prepare(Operation $operation, Instance $target, array $container, array $clone): array
    {
        $items = $material = $directories = [];
        $last = null;
        $blob = static function (#[\SensitiveParameter] string $bytes) use (&$material): array {
            $digest = hash('sha256', $bytes);
            $material[$digest] = $bytes;

            return ['blob' => ['sha256' => $digest]];
        };
        $add = static function (string $type, string $path, array $input, ?string $before = null) use (&$items): void {
            $items[] = ['type' => $type, 'path' => $path, 'input' => ['path' => $path, ...$input],
                ...($before === null ? [] : ['from_step' => $before])];
        };
        $parents = static function (string $path, int $uid, int $gid) use ($add, &$directories): void {
            $folder = '';
            foreach (explode('/', trim(dirname($path), '/')) as $part) {
                if ($part === '') {
                    return;
                }
                $folder .= '/'.$part;
                if (in_array($folder, ['/etc', '/home'], true) || isset($directories[$folder])) {
                    continue;
                }
                $directories[$folder] = true;
                $add('directory', $folder, ['state' => 'directory',
                    'owner' => ['uid' => $uid, 'gid' => $gid, 'mode' => $uid === 0 ? '0755' : '0700']]);
            }
        };
        foreach ($this->stock->files($operation, $target, $container, $clone) as $row) {
            $type = array_key_first($row);
            if ($type === null || count($row) !== 1) {
                throw self::unavailable();
            }
            $file = ValidatedData::object($row[$type]);
            $path = ValidatedData::string($file['path']);
            $owner = ['uid' => ValidatedData::integer($file['uid'] ?? 0), 'gid' => ValidatedData::integer($file['gid'] ?? 0),
                'mode' => ValidatedData::string($file['mode'] ?? '0644')];
            switch ($type) {
                case 'file':
                    $bytes = ValidatedData::string($file['content']);
                    $command = ['state' => 'file', 'content' => $blob($bytes), 'owner' => $owner,
                        ...($owner['mode'] === '0600' ? ['private' => true] : [])];
                    if (($file['parents'] ?? false) === true) {
                        $parents($path, $owner['uid'], $owner['gid']);
                    }
                    if ($path === data_get($clone, 't3.condition')) {
                        $last = ['type' => 'file', 'path' => $path, 'input' => ['path' => $path, ...$command]];
                    } else {
                        $add('file', $path, $command);
                    }
                    break;
                case 'link':
                    if (isset($file['owner'])) {
                        $linkOwner = ValidatedData::object($file['owner']);
                        $parents($path, ValidatedData::integer($linkOwner['uid']), ValidatedData::integer($linkOwner['gid']));
                    }
                    $add('link', $path, ['state' => 'link', 'target' => $file['target']]);
                    break;
                case 'json':
                    $parents($path, $owner['uid'], $owner['gid']);
                    $keys = $this->jsonKeys(ValidatedData::object((array) $file['json']), ValidatedData::nullableString($file['key_value']), ValidatedData::nullableString($file['key']));
                    $read = 'create-prepare-'.count($items);
                    $add('bundle-digest', $path, []);
                    $add('json', $path, ['stopped' => true, 'owner' => $owner,
                        'private_keys' => $blob(json_encode($keys, JSON_THROW_ON_ERROR))], $read);
                    break;
                case 'trust':
                    $root = $this->ca->rootCertificate();
                    $hash = openssl_x509_parse($root)['hash'] ?? null;
                    if (! is_string($hash) || preg_match('/\A[a-f0-9]{8}\z/D', $hash) !== 1) {
                        throw self::unavailable();
                    }
                    $folder = ValidatedData::string($file['hash_directory']);
                    $named = $folder.'/'.basename($path, '.crt').'.pem';
                    $add('file', $path, ['state' => 'file', 'content' => $blob($root), 'owner' => $owner]);
                    $add('link', $named, ['state' => 'link', 'target' => $path]);
                    $add('link', $folder.'/'.$hash.'.0', ['state' => 'link', 'target' => $named]);
                    $bundle = $folder.'/ca-certificates.crt';
                    $read = 'create-prepare-'.count($items);
                    $add('bundle-digest', $bundle, []);
                    $add('trust-bundle', $bundle, ['state' => 'guest_bundle', 'certificate' => $blob($root)], $read);
                    break;
                case 'nss':
                    foreach (ValidatedData::stringList($file['directories']) as $folder) {
                        $add('directory', $folder, ['state' => 'directory', 'owner' => [...$owner, 'mode' => $file['directory_mode']]]);
                    }
                    $add('trust-nss', $path, ['state' => 'guest_nss', 'home' => $file['home'], 'owner' => $owner,
                        'entry' => $file['entry'], 'package' => $file['library'], 'version' => $file['version']]);
                    break;
                default:
                    throw self::unavailable();
            }
        }
        if ($last === null) {
            throw self::unavailable();
        }

        return [[...$items, $last], $material];
    }

    /** @param array<array-key,mixed> $value
     * @return list<array{state:string,pointer:string,value:mixed}>
     */
    private function jsonKeys(array $value, ?string $placeholder, ?string $key, string $prefix = ''): array
    {
        $keys = [];
        foreach ($value as $name => $entry) {
            $pointer = $prefix.'/'.str_replace(['~', '/'], ['~0', '~1'], (string) $name);
            if (is_array($entry) && $entry !== [] && ! array_is_list($entry)) {
                $keys = [...$keys, ...$this->jsonKeys($entry, $placeholder, $key, $pointer)];
            } else {
                $keys[] = ['state' => 'present', 'pointer' => $pointer,
                    'value' => $placeholder !== null && $entry === $placeholder ? $key : $entry];
            }
        }

        return $keys;
    }

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>|null
     */
    private function steps(array $input): ?array
    {
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(5)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_engine_socket')]])
                ->acceptJson()->post('http://127.0.0.1/engine/instance-create-plan', $input);
        } catch (ConnectionException) {
            throw self::unavailable();
        }
        if ($reply->status() === 412) {
            return null;
        }
        if (! $reply->ok() || ! is_array($rows = $reply->json('steps')) || $rows === []) {
            throw self::unavailable();
        }
        $steps = [];
        foreach ($rows as $row) {
            if (! is_array($row) || ! is_string($row['name'] ?? null) || ! is_int($row['node'] ?? null)
                || ! is_string($row['action'] ?? null) || ! is_string($row['target'] ?? null) || ! is_array($row['after'] ?? null)
                || ! is_int($row['budget_ms'] ?? null) || ! is_int($row['resend_ms'] ?? null)
                || ! in_array($row['mode'] ?? null, ['local', 'read', 'output', 'applied'], true)) {
                throw self::unavailable();
            }
            $steps[$row['name']] = [...$row, 'create' => $row['mode'], 'input' => (object) []];
        }

        return $steps;
    }

    /** @param array<string,array<string,mixed>> $steps */
    public function bind(Operation $operation, array $steps): void
    {
        $credential = app(InstanceGitHubReadTokens::class)->line($operation);
        if ($credential !== '') {
            $input = $operation->input;
            $intent = ValidatedData::object($input['rust_create']);
            $intent['credential_sha256'] = $this->bus->putContent(ValidatedData::integer($operation->node_id), $credential)['sha256'];
            $input['rust_create'] = $intent;
            $operation->forceFill(['input' => $input])->save();
        }
        $this->receipts->bind($operation, $steps);
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('instance.create_worker_unavailable', 'The Gateway could not bind the development create plan.', 503);
    }
}
