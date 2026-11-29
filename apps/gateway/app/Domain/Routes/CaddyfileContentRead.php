<?php

declare(strict_types=1);

namespace App\Domain\Routes;

use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use Throwable;

/**
 * The bytes of a Node's Caddyfile, read by ranges as signed `file.read` orders with `content` (feature `file.read_content`,
 * docs/reference/executor.md#signed-reads): a reply holds at most 64 KiB, and a live Caddyfile can hold more. Every range must
 * report the digest of one whole file, and the joined bytes must hold it. A range from another file (a writer replaced it between
 * two ranges) reads the file again from its start, until `$deadline`; a lost reply sends its range again.
 */
final readonly class CaddyfileContentRead
{
    public const string Feature = 'file.read_content';

    /** The largest range one read answers, so its base64 fits a reply. */
    public const int RangeBytes = 32_768;

    /** One read's budget on the bus. */
    private const float SendSeconds = 4.0;

    public function __construct(private NodeReadBus $reads, private MachineBus $bus) {}

    /** Whether the Node's executor reads a file's content. */
    public function available(int $node): bool
    {
        return in_array(self::Feature, $this->bus->nodeFeatures($node), true);
    }

    /**
     * The Caddyfile's whole bytes and their digest, or `absent` and another kind as `file.read` names them.
     *
     * @return array{kind: string, sha256: ?string, content: ?string}
     */
    public function read(int $node, float $deadline): array
    {
        $now = static fn (): float => hrtime(true) / 1e9;
        $signer = ExecutorOrderSigner::fromConfig();
        $content = '';
        $digest = null;
        while ($now() < $deadline) {
            $offset = strlen($content);
            // Each range is its own request: its order lives as long as its own send, never the whole read's budget.
            $budget = min(self::SendSeconds, $deadline - $now());
            try {
                $order = $signer->signRead($node, 'file.read', (string) $node, ['path' => RouteWithdrawalSteps::Caddyfile,
                    'content' => ['offset' => $offset, 'length' => self::RangeBytes]], (int) ceil($budget * 1000));
                $line = $this->reads->read($node, $order, $now() + $budget);
            } catch (Throwable) {
                continue; // A lost connection is a lost reply: the range goes again.
            }
            if ($line === null) {
                continue;
            }
            $read = ($line['status'] ?? null) === 'output' && is_string($line['stdout'] ?? null) ? json_decode($line['stdout'], true) : null;
            if (! is_array($read) || ! in_array($read['state'] ?? null, ['absent', 'present'], true)) {
                break;
            }
            if ($read['state'] === 'absent' || ($read['type'] ?? null) !== 'file') {
                return ['kind' => $read['state'] === 'absent' ? 'absent' : (($read['type'] ?? null) === 'symlink' ? 'link' : 'other'), 'sha256' => null, 'content' => null];
            }
            $range = is_array($read['content'] ?? null) ? $read['content'] : [];
            $bytes = is_string($range['base64'] ?? null) ? base64_decode($range['base64'], true) : false;
            if (! is_string($read['sha256'] ?? null) || ! is_int($read['size'] ?? null) || $bytes === false || ($range['offset'] ?? null) !== $offset) {
                break;
            }
            if ($digest !== null && $read['sha256'] !== $digest) {
                // Another writer replaced the file since the first range: read the new one from its start.
                [$content, $digest] = ['', null];

                continue;
            }
            $digest = $read['sha256'];
            $content .= $bytes;
            if (strlen($content) >= $read['size'] || $bytes === '') {
                if (strlen($content) === $read['size'] && hash('sha256', $content) === $digest) {
                    return ['kind' => 'file', 'sha256' => $digest, 'content' => $content];
                }
                [$content, $digest] = ['', null];
            }
        }

        throw new EngineStepRefusal('route.withdraw_failed', "The Caddyfile on Node {$node} could not be read whole.");
    }
}
