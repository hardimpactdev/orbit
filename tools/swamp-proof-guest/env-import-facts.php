<?php

declare(strict_types=1);

// The env:import proof's guest program on the nested Gateway (swamp/proof/env/import.cases.yaml), JSON on stdin, one JSON line out:
//   {"plant": {"project": <id>, "node": <id>, "name": "proof-env-<8 hex>-<word>", "laravel": bool}}
//       Case input, historical: a host checkout not yet migrated by instance:migrate. Orbit makes no new host (non-container)
//       Instance, so this row stands for one an older Orbit made; its checkout folder is made on the Node by the runner.
//   {"values": <instance id>}
//       What the Gateway stores for the Instance: each key with the SHA-256 of its value, never the value.
//   {"remove": <instance id>, "name": "..."}  removes a planted row again, by its id and name.

use App\Models\Instance;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
const NAME = '/\Aproof-env-[0-9a-f]{8}-[a-z]+\z/D';

$result = match (true) {
    isset($input['plant']) => plant($input['plant']),
    isset($input['values']) => values((int) $input['values']),
    isset($input['remove']) => ['removed' => Instance::query()->whereKey((int) $input['remove'])
        ->where('name', (string) ($input['name'] ?? ''))->whereRaw("name LIKE 'proof-env-%'")->delete()],
    default => throw new InvalidArgumentException('plant, values or remove'),
};
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES)."\n";

/** @param array<string,mixed> $plant
 * @return array<string,int>
 */
function plant(array $plant): array
{
    $name = (string) $plant['name'];
    if (preg_match(NAME, $name) !== 1 || ! is_int($plant['project']) || ! is_int($plant['node']) || ! is_bool($plant['laravel'])) {
        throw new InvalidArgumentException('a planted host checkout is proof-env-<8 hex>-<word>, a Project, a Node and laravel');
    }
    $instance = new Instance;
    $instance->forceFill(['project_id' => $plant['project'], 'node_id' => $plant['node'], 'name' => $name,
        'checkout_path' => '/home/orbit/'.$name, 'branch' => 'main', 'status' => 'active', 'provisioning_step' => 'active',
        'development_projection_pending' => false, 'source_is_laravel' => $plant['laravel']])->save();

    return ['instance' => $instance->id];
}

/** @return array<string,mixed> */
function values(int $instance): array
{
    $rows = DB::table('instance_environment_values')->where('instance_id', $instance)->orderBy('env_key')->get(['env_key']);
    $values = [];
    foreach (App\Models\InstanceEnvironmentValue::query()->where('instance_id', $instance)->get() as $row) {
        $values[$row->env_key] = hash('sha256', (string) $row->env_value);
    }
    ksort($values);

    return ['keys' => $rows->pluck('env_key')->all(), 'sha256' => $values];
}
