<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Operations\OperationBroadcaster;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;

final readonly class RustFirewallNotices
{
    public function __construct(private RecordEventBroadcaster $broadcaster) {}

    /** Called by the Gateway's existing machine-bus subscriber, including while the Rust worker is offline. */
    public function relay(): void
    {
        foreach (DB::table('rust_firewall_notices')->orderBy('id')->limit(16)->get() as $row) {
            $type = RecordEventType::from((string) $row->type);
            $notice = ValidatedData::object(json_decode((string) $row->notice, true, flags: JSON_THROW_ON_ERROR));
            $id = ValidatedData::integer($notice['id']);
            $at = Carbon::parse((string) $row->created_at, 'UTC');
            // Match stock best-effort delivery. Claim each snapshot before network I/O so a restart never replays it.
            if (DB::table('rust_firewall_notices')->where('id', $row->id)->delete() === 0) {
                continue;
            }
            $context = ['type' => $type->value, 'id' => $id];
            if ($type === RecordEventType::OperationUpdated) {
                $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, OperationBroadcaster::channel($id), $at), $context);
            }
            if ($row->fleet) {
                $this->broadcaster->deliver(new RecordBroadcast($type, $id, $notice, 'orbit', $at), $context);
            }
        }
    }
}
