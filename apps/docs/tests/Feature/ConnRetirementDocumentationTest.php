<?php

declare(strict_types=1);

it('links the Conn migration review packet to existing briefs, charts and stock workflows', function (): void {
    $packet = dirname(base_path(), 2).'/apps/gateway-rust/conn-project-tasks-design/review-packets/02-conn.md';
    preg_match_all('~\]\((\.\.?/[^)#]+)(?:#[^)]*)?\)~', (string) file_get_contents($packet), $matches);

    expect($matches[1])->not->toBeEmpty();
    foreach ($matches[1] as $path) {
        expect(dirname($packet).'/'.$path)->toBeFile();
    }
});
