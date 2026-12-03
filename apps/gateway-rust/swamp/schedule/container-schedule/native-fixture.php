<?php

declare(strict_types=1);

use App\Domain\Projects\DevelopmentDeployStep;
use App\Domain\Projects\ProjectDevelopmentDeployStepStore;

app(ProjectDevelopmentDeployStepStore::class)->create($project, new DevelopmentDeployStep(
    'record-checkout', 'test "$(id -un)" = agent && test "$(cat version)" = deployed && git rev-parse HEAD > "$HOME/.schedule-deploy-proof"', 30,
), null, null);
touch($dir.'/native/seeded');
