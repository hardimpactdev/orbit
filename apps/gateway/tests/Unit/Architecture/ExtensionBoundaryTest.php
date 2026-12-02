<?php

declare(strict_types=1);

it('proves core App code never references Orbit\\Extensions', function (): void {
    $appDir = dirname(__DIR__, 3).'/app';
    $iterator = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($appDir));
    $violations = [];

    /** @var SplFileInfo $file */
    foreach ($iterator as $file) {
        if (! $file->isFile() || $file->getExtension() !== 'php') {
            continue;
        }
        $contents = file_get_contents($file->getPathname());
        if ($contents === false || ! str_contains($contents, 'Orbit\\Extensions')) {
            continue;
        }
        foreach (token_get_all($contents) as $token) {
            if (! is_array($token)) {
                continue;
            }
            [$id, $text, $line] = $token;
            if (in_array($id, [T_COMMENT, T_DOC_COMMENT, T_CONSTANT_ENCAPSED_STRING, T_ENCAPSED_AND_WHITESPACE], true)) {
                continue;
            }
            if (str_contains($text, 'Orbit\\Extensions')) {
                $violations[] = str_replace($appDir.'/', 'app/', $file->getPathname()).':'.$line.' -> '.$text;
            }
        }
    }

    expect($violations)->toBe([]);
});
