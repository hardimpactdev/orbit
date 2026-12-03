<?php

declare(strict_types=1);

use App\Domain\Nodes\NodeExecutorInput;
use App\Domain\Nodes\RoleName;

// The target gets the enabled file the managed Linux install would write for this role.
require $argv[1].'/vendor/autoload.php';
$role = $argv[3] === 'roleless' ? null : RoleName::from($argv[3]);
$db = new PDO('sqlite:'.$argv[2]);
if ($role !== null) {
    $db->prepare("INSERT INTO node_roles (node_id, role, status, created_at, updated_at) VALUES (2, ?, 'active', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)")
        ->execute([$role->value]);
}
$roles = array_map(RoleName::from(...), $db->query('SELECT role FROM node_roles WHERE node_id=2')->fetchAll(PDO::FETCH_COLUMN));
$intent = NodeExecutorInput::intent('2', 'orbit', 'fixture', $roles, ['fixture' => ['url' => 'file:///fixture', 'sha256' => 'fixture']], ['fixture'], $argv[4]);
echo $intent['enabled'];
