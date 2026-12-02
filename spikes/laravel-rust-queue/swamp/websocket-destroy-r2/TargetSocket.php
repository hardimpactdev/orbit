<?php

declare(strict_types=1);

use GuzzleHttp\Psr7\Message;
use GuzzleHttp\Psr7\Request;
use Ratchet\RFC6455\Handshake\ResponseVerifier;
use Ratchet\RFC6455\Messaging\CloseFrameChecker;
use Ratchet\RFC6455\Messaging\Frame;
use Ratchet\RFC6455\Messaging\FrameInterface;
use Ratchet\RFC6455\Messaging\MessageBuffer;
use Ratchet\RFC6455\Messaging\MessageInterface;

/** The target socket exposes the actual RFC 6455 close code. */
final class TargetSocket
{
    /** @var resource */
    private $stream;

    private MessageBuffer $buffer;

    public readonly int $upgradeStatus;

    public ?int $closeCode = null;

    public ?int $pusherError = null;

    public ?string $socketId = null;

    /** @var list<string> */
    public array $events = [];

    public function __construct(string $key, string $ca)
    {
        $context = stream_context_create(['ssl' => ['peer_name' => 'reverb.orbit', 'cafile' => $ca, 'verify_peer' => true, 'verify_peer_name' => true]]);
        $socket = stream_socket_client('tls://10.232.0.2:443', $errno, $error, 3, STREAM_CLIENT_CONNECT, $context);
        check(is_resource($socket), 'Target TLS connection failed');
        $this->stream = $socket;
        stream_set_timeout($socket, 3);
        $request = new Request('GET', "https://reverb.orbit/app/$key?protocol=7&client=destroy-proof&version=1", [
            'Connection' => 'Upgrade', 'Upgrade' => 'websocket', 'Sec-WebSocket-Version' => '13',
            'Sec-WebSocket-Key' => base64_encode(random_bytes(16)),
        ]);
        fwrite($socket, Message::toString($request));
        $headers = '';
        while (($line = fgets($socket, 8192)) !== false && strlen($headers) < 32768) {
            $headers .= $line;
            if ($line === "\r\n") {
                break;
            }
        }
        check(str_ends_with($headers, "\r\n\r\n"), 'Target upgrade produced no complete HTTP response');
        $response = Message::parseResponse($headers);
        $this->upgradeStatus = $response->getStatusCode();
        if ($this->upgradeStatus !== 101) {
            return;
        }
        check((new ResponseVerifier)->verifyAll($request, $response), 'Target upgrade response did not confirm the client key');
        stream_set_blocking($socket, false);
        $this->buffer = new MessageBuffer(new CloseFrameChecker, $this->message(...), $this->control(...), expectMask: false);
    }

    public function send(array $message): void
    {
        $this->frame(new Frame(json_encode($message, JSON_THROW_ON_ERROR)));
    }

    public function pump(): void
    {
        $read = [$this->stream];
        $write = $except = null;
        if (stream_select($read, $write, $except, 0, 100000) > 0) {
            $data = fread($this->stream, 65536);
            if (is_string($data) && $data !== '') {
                $this->buffer->onData($data);
            }
        }
    }

    public function close(): void
    {
        fclose($this->stream);
    }

    private function message(MessageInterface $message): void
    {
        $row = json_decode($message->getPayload(), true, flags: JSON_THROW_ON_ERROR);
        $data = is_string($row['data']) ? json_decode($row['data'], true, flags: JSON_THROW_ON_ERROR) : $row['data'];
        $this->events[] = $row['event'];
        switch ($row['event']) {
            case 'pusher:connection_established':
                $this->socketId = $data['socket_id'];
                break;
            case 'pusher:error':
                $this->pusherError = $data['code'];
                break;
            case 'pusher:ping':
                $this->send(['event' => 'pusher:pong', 'data' => (object) []]);
                break;
            case 'fixture.event':
                $this->events[] = 'fixture.event/'.$data['nonce'];
                break;
        }
    }

    private function control(FrameInterface $frame): void
    {
        switch ($frame->getOpcode()) {
            case Frame::OP_PING:
                $this->frame(new Frame($frame->getPayload(), opcode: Frame::OP_PONG));
                break;
            case Frame::OP_CLOSE:
                $payload = $frame->getPayload();
                check(strlen($payload) >= 2, 'Target close frame had no status code');
                $this->closeCode = unpack('n', $payload)[1];
                @fwrite($this->stream, (new Frame($payload, opcode: Frame::OP_CLOSE))->maskPayload()->getContents());
                break;
        }
    }

    private function frame(Frame $frame): void
    {
        fwrite($this->stream, $frame->maskPayload()->getContents());
    }
}
