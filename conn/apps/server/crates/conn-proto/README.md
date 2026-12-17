# conn-proto

Pure-Rust binary wire protocol shared by `conn-server`, `conn-client`, GPUI (`conn-app`), and iOS (`conn-ffi`).

## Wire format

Every framed message starts with a 1-byte compression flag:

- `0x00` (`FLAG_RAW`): raw `postcard` payload.
- `0x01` (`FLAG_LZ4`): `lz4_flex` size-prepended compressed `postcard` payload.

`encode_frame` compresses payloads strictly larger than 4 KiB (`COMPRESSION_THRESHOLD_BYTES`) and falls back to `FLAG_RAW` if compression does not shrink the frame. `decode_frame_with_limit` checks the declared uncompressed size before allocating.

## Canonical models

- `Turn`, `TurnItem`, `TurnItemKind`, `TurnItemStatus`, `TurnStatus`
- `ThreadSnapshot`, `TurnBatch`
- `LiveFrame::{Begin, Append, Replace, Clear, TurnSettled}`
- `ClientFrame`, `ServerFrame`, `RpcRequest`, `RpcExit`, `StreamChunkItem`
- `StreamLane` (`Urgent = 0`, `Realtime = 1`, `Bulk = 2`) for prioritized QUIC streams
- `TransportKind` and `QuicEndpointInfo` for protocol negotiation and cert-pinned discovery
