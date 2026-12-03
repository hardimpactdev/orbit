<?php

declare(strict_types=1);

if (($_SERVER['REQUEST_METHOD'] ?? '') !== 'POST' || ($_SERVER['REQUEST_URI'] ?? '') !== '/v1/responses') {
    http_response_code(404);
    exit;
}

// The fixture owns this namespace; the response verifies substitution without returning or logging either key.
$anchor = @file_get_contents('/etc/orbit/ai-router-guard/anchor.key');
$header = $_SERVER['HTTP_AUTHORIZATION'] ?? '';
if (! is_string($anchor)) {
    http_response_code(422);
    exit;
}
http_response_code(hash_equals('Bearer '.trim($anchor), $header) ? 204 : 422);
