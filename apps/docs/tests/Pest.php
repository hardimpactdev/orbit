<?php

declare(strict_types=1);

use Tests\TestCase;

// The Docs suite runs offline, including its Git and Composer fixtures.
foreach (['GITHUB_TOKEN', 'GH_TOKEN', 'COMPOSER_AUTH'] as $name) {
    putenv($name);
    unset($_ENV[$name], $_SERVER[$name]);
}

uses(TestCase::class)->in('Feature');
