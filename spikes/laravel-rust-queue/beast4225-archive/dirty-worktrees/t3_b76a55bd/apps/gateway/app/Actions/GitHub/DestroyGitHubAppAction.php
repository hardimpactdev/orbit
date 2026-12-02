<?php

declare(strict_types=1);

namespace App\Actions\GitHub;

use App\Data\GitHub\GitHubAppData;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\GitHub\RustGitHubAppDestroy;
use Illuminate\Http\Request;

/**
 * Deletes the App's stored identity and private key. GitHub offers no API that deletes an App
 * registration, so the result carries the GitHub page where the owner deletes it.
 */
final readonly class DestroyGitHubAppAction
{
    public function __construct(
        private GitHubAppStore $store,
        private RustGitHubAppDestroy $writer,
    ) {}

    public function handle(Request $request): GitHubAppData
    {
        if ($this->writer->eligible()) {
            ['credentials' => $credentials, 'canonical_plain_metadata' => $canonical] = $this->store->credentialsForSqliteDestroy();
        } else {
            $credentials = $this->store->credentials();
            $canonical = false;
        }

        if (! $credentials instanceof GitHubAppCredentials) {
            throw new ResourceOperationException(
                errorCode: 'github.app_missing',
                message: 'The Gateway has no GitHub App.',
                status: 404,
            );
        }

        $formerApp = new GitHubAppData($credentials, []);
        if ($canonical) {
            $this->writer->delete($request, $credentials->appId);
        } else {
            $this->store->delete();
        }

        return $formerApp;
    }
}
