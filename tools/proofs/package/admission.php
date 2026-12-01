<?php

declare(strict_types=1);

use App\Infrastructure\Tools\AptToolManager;

require __DIR__.'/php/apps/gateway/vendor/autoload.php';
// This pure public validator takes no services. No Gateway database or enrolled Node is consulted.
$manager = (new ReflectionClass(AptToolManager::class))->newInstanceWithoutConstructor();
foreach (array_slice($argv, 1) as $name) {
    echo json_encode([$name, $manager->validatePackage($name)])."\n";
}
