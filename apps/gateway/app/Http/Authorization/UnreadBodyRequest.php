<?php

declare(strict_types=1);

namespace App\Http\Authorization;

use Illuminate\Http\Request;
use Illuminate\Support\Arr;
use Symfony\Component\HttpFoundation\InputBag;

/**
 * A copy of a request whose body the Gateway refused unread. Input comes from the query string only. Every input field
 * read that the query string lacks is noted, because the body could have held it.
 */
final class UnreadBodyRequest extends Request
{
    /** @var array<string, true> */
    private array $bodyFields = [];

    public static function of(Request $from): self
    {
        $probe = new self($from->query->all(), [], $from->attributes->all(), $from->cookies->all(), [], $from->server->all());
        $probe->headers->replace($from->headers->all());
        $probe->setJson(new InputBag);
        $probe->setUserResolver($from->getUserResolver());
        $probe->setRouteResolver($from->getRouteResolver());

        return $probe;
    }

    /** @return list<string> the fields read that only the body could have supplied; `*` stands for all input */
    public function bodyFields(): array
    {
        return array_keys($this->bodyFields);
    }

    /** The refused body is never read: the content is empty, and no stream is offered. */
    #[\Override]
    public function getContent(bool $asResource = false): string
    {
        return $asResource ? throw new \LogicException('The refused request body has no stream.') : '';
    }

    /**
     * @param  string|null  $key
     * @param  mixed  $default
     */
    #[\Override]
    public function input($key = null, $default = null): mixed
    {
        $this->noteRead($key);

        return parent::input($key, $default);
    }

    /** @param  string|array<int, string>  $key */
    #[\Override]
    public function has($key): bool
    {
        $keys = is_array($key) ? $key : func_get_args();

        foreach ($keys as $field) {
            $this->noteRead($field);
        }

        return array_all($keys, fn (mixed $field): bool => is_string($field) && Arr::has($this->query->all(), $field));
    }

    private function noteRead(mixed $key): void
    {
        if ($key === null) {
            $this->bodyFields['*'] = true;
        } elseif (is_string($key) && ! Arr::has($this->query->all(), $key)) {
            $this->bodyFields[$key] = true;
        }
    }
}
