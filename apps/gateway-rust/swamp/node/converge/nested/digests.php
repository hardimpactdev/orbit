<?php

declare(strict_types=1);

use App\Domain\Nodes\NodeConvergePhaseDigest;
use App\Domain\Nodes\NodeDesiredConvergeInput;
use App\Infrastructure\Nodes\NodeCliFootprint;
use App\Models\Node;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$node = Node::findOrFail(1);
if ($argv[1] === 'record') {
    $data = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
    $app->make(NodeConvergePhaseDigest::class)->record($node->id, $data['digests'], full: true);
    exit;
}
$intent = $app->make(NodeDesiredConvergeInput::class)->baseIntent($node);
$cli = $intent['cli']['release'];
if (($cli['version'] ?? null) !== '0.11115.0' || $cli['sha256'] !== hash_file('sha256', $argv[2].'/cli')) {
    throw new RuntimeException('fixture CLI pin unavailable');
}
file_put_contents($argv[2].'/cli-path', NodeCliFootprint::binaryPath($cli['version']));
echo json_encode(['intent' => [...$intent, 'automatic' => false, 'recorded_digests' => []],
    'verifier' => $node->agent_secret_hash], JSON_THROW_ON_ERROR);
