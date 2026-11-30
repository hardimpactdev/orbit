<?php

declare(strict_types=1);

namespace App\Commands\Projects;

use App\Commands\Concerns\ReadsTaskAgentOptions;
use App\Commands\GatewayCommand;
use App\Commands\Projects\Concerns\ParsesTaskWorkspaceRouted;
use App\Commands\Tasks\TaskCommand;
use App\Repositories\GatewayConfigRepository;
use App\Services\GatewayConnectorFactory;
use Orbit\Sdk\Requests\Projects\UpdateProjectRequest;
use Orbit\Sdk\Responses\Projects\ProjectResponse;

final class UpdateProjectCommand extends GatewayCommand
{
    use ParsesTaskWorkspaceRouted;
    use ReadsTaskAgentOptions;

    /** The container servers a Project chooses from (docs/reference/projects.md#container-server). */
    private const array CONTAINER_SERVERS = ['t3', 'conn'];

    #[\Override]
    protected $signature = 'project:update
        {project : Numeric project ID}
        {--name= : New display name}
        {--type= : New Project type}
        {--slug= : New Project slug}
        {--repository= : New repository access URL}
        {--source-access= : How Orbit reads a private github.com repository: github_app or gh_cli}
        {--default-branch= : New stored default branch}
        {--root= : New repository-relative root; package types may use .}
        {--task-check= : New task check command for task baselines and handoffs}
        {--clear-task-check : Remove the task check command so tasks run no check command}
        {--task-workspace-routed= : Change routing for future task workspaces (true or false)}
        {--default-auto-deploy= : Whether each new commit of the default branch deploys the container default (true or false)}
        {--merge-check= : The check that must pass on a head before Orbit merges it, such as "Required checks"}
        {--clear-merge-check : Remove the merge check}
        {--task-implementer-provider= : Default implementer provider of task copies, such as claude; the Gateway refuses a provider, model and effort it cannot run together}
        {--task-implementer-model= : Default implementer model of task copies, such as claude-opus-5-5}
        {--task-implementer-effort= : Default implementer effort, such as high; each provider and Antigravity model takes its own efforts}
        {--task-reviewer-provider= : Default reviewer provider of task copies}
        {--task-reviewer-model= : Default reviewer model of task copies}
        {--task-reviewer-effort= : Default reviewer effort}
        {--clear-task-implementer-agent : Clear the implementer defaults, so the Gateway defaults apply}
        {--clear-task-reviewer-agent : Clear the reviewer defaults}
        {--task-pr-mode= : review_before_pr or pr_when_done: the mode of task copy groups that set none}
        {--clear-task-pr-mode : Remove the Project\'s mode, so its task groups use the Gateway\'s default}
        {--container-server= : t3 or conn: the server of the Project\'s containers that Orbit makes after the change}
        {--engine-composed= : The Operation kinds whose composed plan the Project runs. HTTP and MCP take a JSON array, such as ["instance.create"], and [] clears it. CLI syntax only: comma-separated kinds, such as instance.create,instance.finalize, and --engine-composed= clears them}
        {--json : Return machine-readable JSON}';

    #[\Override]
    protected $description = 'Update a project.';

    public function handle(
        GatewayConfigRepository $repository,
        GatewayConnectorFactory $connectors,
    ): int {
        $projectId = $this->positiveId('project', 'Project', 'project.id_invalid');

        if ($projectId === null) {
            return self::FAILURE;
        }

        $name = $this->stringOption('name');
        $type = $this->stringOption('type');
        $slug = $this->stringOption('slug');
        $repositoryUrl = $this->stringOption('repository');
        $sourceAccess = $this->stringOption('source-access');
        $defaultBranch = $this->stringOption('default-branch');
        $root = $this->stringOption('root');
        $taskCheck = $this->stringOption('task-check');
        $clearTaskCheck = $this->option('clear-task-check') === true;

        if ($slug !== null && (strlen($slug) > 63 || preg_match('/[\x00-\x1F\x7F]/', $slug) === 1)) {
            return $this->renderGatewayFailure(
                'project.slug_invalid',
                'Project slug is invalid.',
            );
        }

        if ($repositoryUrl !== null && ! $this->hasSafeRepositoryInput($repositoryUrl)) {
            return $this->renderGatewayFailure(
                'project.repository_invalid',
                'Repository URL is invalid.',
            );
        }

        if ($type !== null && ! in_array($type, ['monorepo', 'laravel-app', 'symfony-app', 'laravel-package', 'node-package'], true)) {
            return $this->renderGatewayFailure(
                'project.type_invalid',
                'Project type must be monorepo, laravel-app, symfony-app, laravel-package, or node-package.',
            );
        }

        if ($sourceAccess !== null && ! in_array($sourceAccess, ['github_app', 'gh_cli'], true)) {
            return $this->renderGatewayFailure(
                'project.source_access_invalid',
                'Source access must be github_app or gh_cli.',
            );
        }

        if ($taskCheck !== null && $clearTaskCheck) {
            return $this->renderGatewayFailure('project.task_check_conflict', 'Choose either --task-check or --clear-task-check.');
        }

        if ($taskCheck !== null && (trim($taskCheck) === '' || strlen($taskCheck) > 4096)) {
            return $this->renderGatewayFailure('project.task_check_invalid', 'Task check command is invalid.');
        }

        $taskWorkspaceRouted = $this->taskWorkspaceRouted();
        $mergeCheck = $this->stringOption('merge-check');
        $clearMergeCheck = $this->option('clear-merge-check') === true;

        if ($mergeCheck !== null && $clearMergeCheck) {
            return $this->renderGatewayFailure('project.merge_check_conflict', 'Choose either --merge-check or --clear-merge-check.');
        }

        if ($mergeCheck !== null && (trim($mergeCheck) === '' || strlen($mergeCheck) > 255)) {
            return $this->renderGatewayFailure('project.merge_check_invalid', 'Merge check name is invalid.');
        }

        $taskAgents = $this->taskAgentsOption('task-', 'project', clearable: true);

        if ($taskAgents === false) {
            return self::FAILURE;
        }

        $taskPrMode = $this->stringOption('task-pr-mode');
        $clearTaskPrMode = $this->option('clear-task-pr-mode') === true;

        if ($taskPrMode !== null && $clearTaskPrMode) {
            return $this->renderGatewayFailure('project.task_pr_mode_conflict', 'Choose either --task-pr-mode or --clear-task-pr-mode.');
        }

        if ($taskPrMode !== null && ! in_array($taskPrMode, TaskCommand::PR_MODES, true)) {
            return $this->renderGatewayFailure('project.task_pr_mode_invalid', 'The task pull request mode must be review_before_pr or pr_when_done.');
        }

        $containerServer = null;
        // A given option must name a server: an empty value is refused, not dropped.
        if ($this->input->hasParameterOption('--container-server')) {
            $containerServer = $this->option('container-server');
            if (! in_array($containerServer, self::CONTAINER_SERVERS, true)) {
                return $this->renderGatewayFailure('project.container_server_invalid', 'The container server must be t3 or conn.');
            }
        }

        $engineComposed = null;
        // A given option is the whole list: an empty value sends `[]`, which clears it. The Gateway checks the kinds.
        if ($this->input->hasParameterOption('--engine-composed')) {
            $value = trim((string) $this->option('engine-composed'));
            $engineComposed = $value === '' ? [] : array_map(trim(...), explode(',', $value));
            if (in_array('', $engineComposed, true)) {
                return $this->renderGatewayFailure('project.engine_composed_invalid', 'Engine composed kinds must be a comma-separated list with no empty kind.');
            }
        }

        if (! $taskWorkspaceRouted['valid']) {
            return $this->renderGatewayFailure(
                'project.task_workspace_routed_invalid',
                'Task workspace routed must be true or false.',
            );
        }

        $defaultAutoDeploy = null;
        if ($this->input->hasParameterOption('--default-auto-deploy')) {
            $value = $this->option('default-auto-deploy');
            if ($value !== 'true' && $value !== 'false') {
                return $this->renderGatewayFailure('project.default_auto_deploy_invalid', 'Default auto-deploy must be true or false.');
            }
            $defaultAutoDeploy = $value === 'true';
        }

        if ($name === null && $type === null && $slug === null && $repositoryUrl === null && $sourceAccess === null && $defaultBranch === null && $root === null && $taskCheck === null && ! $clearTaskCheck && $taskWorkspaceRouted['value'] === null
            && $mergeCheck === null && ! $clearMergeCheck && $taskAgents === null && $taskPrMode === null && ! $clearTaskPrMode && $defaultAutoDeploy === null && $containerServer === null && $engineComposed === null) {
            return $this->renderGatewayFailure(
                'project.update_required',
                'Provide at least one Project update.',
            );
        }

        $connector = $this->gatewayConnector($repository, $connectors);

        if ($connector === null) {
            return self::FAILURE;
        }

        $project = $this->sendWithProgress(
            $connector,
            new UpdateProjectRequest(
                projectId: $projectId,
                type: $type,
                name: $name,
                slug: $slug,
                repositoryUrl: $repositoryUrl,
                defaultBranch: $defaultBranch,
                root: $root,
                taskCheck: $clearTaskCheck ? null : $taskCheck,
                taskCheckProvided: $clearTaskCheck || $taskCheck !== null,
                sourceAccess: $sourceAccess,
                taskWorkspaceRouted: $taskWorkspaceRouted['value'],
                mergeCheck: $clearMergeCheck ? null : $mergeCheck,
                mergeCheckProvided: $clearMergeCheck || $mergeCheck !== null,
                taskAgents: $taskAgents,
                taskPrMode: $taskPrMode,
                taskPrModeProvided: $taskPrMode !== null || $clearTaskPrMode,
                defaultAutoDeploy: $defaultAutoDeploy,
                containerServer: $containerServer,
                engineComposed: $engineComposed,
            ),
            ProjectResponse::class,
            ['Update Project', 'Updating Project', 'Updated Project'],
        );

        if (! $project instanceof ProjectResponse) {
            return self::FAILURE;
        }

        if ($this->option('json') === true) {
            $this->writeJson($project->toArray());

            return self::SUCCESS;
        }

        $this->writeHumanMessage("Project [{$project->slug}] updated.");
        $this->writeHumanMessage("Request ID: {$project->requestId}");

        return self::SUCCESS;
    }

    private function hasSafeRepositoryInput(string $repositoryUrl): bool
    {
        if (
            strlen($repositoryUrl) > 2048
            || preg_match('/\A\S+\z/uD', $repositoryUrl) !== 1
            || str_contains($repositoryUrl, '?')
            || str_contains($repositoryUrl, '#')
            || preg_match('/[\x00-\x20\x7F]/', $repositoryUrl) === 1
            || preg_match('/[\p{C}\p{Z}]/u', $repositoryUrl) === 1
        ) {
            return false;
        }

        if (preg_match('/(?:token|password|secret|key|credential)\s*=/i', $repositoryUrl) === 1) {
            return false;
        }

        $parts = parse_url($repositoryUrl);

        if (! is_array($parts)) {
            return false;
        }

        if (array_key_exists('pass', $parts)) {
            return false;
        }

        $user = $parts['user'] ?? null;

        return $user === null || ($parts['scheme'] ?? null) === 'ssh' && $user === 'git';
    }
}
