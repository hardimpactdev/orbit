<?php

declare(strict_types=1);

namespace Orbit\Extensions\Vault\Actions;

use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use Carbon\CarbonImmutable;
use Illuminate\Support\Facades\Config;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Vault\Domain\DatabaseCredentialCatalog;
use Orbit\Extensions\Vault\Domain\VaultException;
use Orbit\Extensions\Vault\Domain\VaultSettings;
use Orbit\Extensions\Vault\Models\VaultItem;

/** Records a collection reconciliation; it never contacts Vaultwarden. */
final readonly class SyncVaultAction
{
    public const int VerifyEveryMinutes = 60;

    public function __construct(private VaultSettings $settings, private DatabaseCredentialCatalog $catalog, private StartVaultOperationAction $operations) {}

    public function execute(string $trigger = 'operator'): Operation
    {
        $local = $this->operations->supportsLocal('sync');

        return DB::transaction(fn (): Operation => $this->admit($trigger, $local));
    }

    private function admit(string $trigger, bool $local): Operation
    {
        $configuration = $this->settings->configuration() ?? throw new VaultException('vault.not_configured', 'Vaultwarden is not set up. Run vault:setup first.', 409);
        $wanted = [];
        foreach ($this->catalog->build()['items'] as $item) {
            $wanted[] = ['source' => $item->source, 'fingerprint' => $item->fingerprint($configuration->organizationId, $configuration->collectionId, Config::string('app.key')),
                'cipher' => ['name' => $item->cipher->name, 'notes' => $item->cipher->notes, 'fields' => $item->cipher->fields]];
        }

        $ledger = VaultItem::query()->orderBy('id')->get(['source', 'cipher_id', 'revision_date', 'fingerprint'])
            ->map(static fn (VaultItem $item): array => ['source' => $item->source, 'cipher_id' => $item->cipher_id,
                'revision_date' => $item->revision_date, 'fingerprint' => $item->fingerprint])->all();

        return $this->operations->execute('sync', [
            ...$configuration->toStoredArray(), 'wanted' => $wanted,
            'ledger' => $ledger,
        ], $trigger, $local && count($wanted) <= 1 && count($ledger) <= 1
            && ($wanted === [] || $ledger === [] || $wanted[0]['source'] === $ledger[0]['source']));
    }

    /** A tick records at most one intent and skips an unchanged collection between hourly checks. */
    public function scheduled(): ?Operation
    {
        $unfinished = Operation::query()->where('target_type', 'vault')
            ->whereNotIn('status', [OperationStatus::Succeeded->value, OperationStatus::Failed->value, OperationStatus::Cancelled->value])
            ->oldest('id')->first();
        if ($unfinished instanceof Operation) {
            return null;
        }
        $configuration = $this->settings->configuration();
        if ($configuration === null) {
            return null;
        }
        $now = CarbonImmutable::now();
        $verified = $this->settings->lastVerifiedAt();
        if (app(ShowVaultStatusAction::class)->execute()->pending === 0 && $verified !== null && $verified->addMinutes(self::VerifyEveryMinutes)->greaterThan($now)) {
            return null;
        }

        return $this->execute('schedule');
    }
}
