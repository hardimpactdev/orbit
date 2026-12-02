<?php

declare(strict_types=1);

namespace App\Domain\RoutedClients;

use App\Models\Node;

/**
 * The one mapping from an AI router provider to the Conn client that uses it (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md).
 * The ai-router extension binds it; containers and agent Nodes both read it. It answers while the extension is disabled, as a
 * container's settings need it.
 */
interface RoutedAgentClients
{
    /**
     * The provider instances of a container's T3 or Conn Server settings: a task copy's per-effort Claude and Codex instances, and on
     * the Conn Server the Antigravity instance, whose API key is `$key`.
     *
     * @return array<string, array<string, mixed>>
     */
    public function containerInstances(bool $copy, bool $conn, string $key): array;

    /**
     * Codex's model provider: Codex sends its calls to `$origin` with `/v1` and the bearer from the variable `$envKey`. Codex sends no
     * key without `env_key`, so this is the one rule for a container's `config.toml` and an agent Node's launch arguments.
     *
     * @return array{name: string, base_url: string, env_key: string, wire_api: string, supports_websockets: bool}
     */
    public function codexProvider(string $origin, string $envKey): array;

    /**
     * Claude Code's environment: its base URL, the origin without `/v1`, and its key as the bearer token.
     *
     * @return array{ANTHROPIC_BASE_URL: string, ANTHROPIC_AUTH_TOKEN: string}
     */
    public function claudeEnvironment(string $origin, string $key): array;

    /** The model environment line that sends the Conn Server's Gemini calls to `$origin`, which takes no `/v1`. */
    public function containerGeminiEnvironment(string $origin): string;

    /** The desired routed clients of an agent Node from the live router snapshot. */
    public function profile(Node $node): RoutedClientProfile;

    /**
     * The CLIs the Node's `agent` role selects with its `clients` input, or null when it names none, which selects every routed CLI
     * that has a mapping entry.
     *
     * @return list<string>|null
     */
    public function selected(Node $node): ?array;

    /**
     * The client key the router itself accepts from a direct client, as setup stores it (RoutedClientProfile::$keyReference); null
     * until setup has one, when the converge writes nothing.
     */
    public function clientKey(): ?string;

    /** The digest of the snapshot's routed providers and their models: a change starts the client converge on agent Nodes. */
    public function routingDigest(): string;

    /**
     * The providers and model IDs listed by the AI router's authoritative snapshot, keyed by provider name (`claude`, `codex`,
     * `antigravity`, …), or null when no authoritative snapshot is available yet.
     *
     * @return array<string, list<string>>|null
     */
    public function offeredModels(): ?array;
}
