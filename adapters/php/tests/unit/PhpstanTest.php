<?php

declare(strict_types=1);

use Sace\PhpAdapter\Phpstan;
use Sace\PhpAdapter\Server;

/** Fixture copy with phpstan.neon and a stub `vendor/bin/phpstan` speaking PHPStan's JSON format. */
function phpstanRepo(): array
{
    $dir = T::tempDir('phpstan');
    T::copyTree(T::FIXTURE, $dir);
    file_put_contents($dir . '/phpstan.neon', "parameters:\n    level: 5\n    paths:\n        - app\n");
    @mkdir($dir . '/vendor/bin', 0777, true);
    file_put_contents($dir . '/vendor/bin/phpstan', <<<'PHP'
<?php
// Stub PHPStan: `PHPSTAN_BAD` lines are errors, files mentioning `LEGACY` carry one old error.
$files = array_values(array_filter(array_slice($argv, 1), fn ($a) => is_file($a) && str_ends_with($a, '.php')));
$out = ['totals' => ['errors' => 0, 'file_errors' => 0], 'files' => [], 'errors' => []];
foreach ($files as $f) {
    $text = file_get_contents($f);
    if (str_contains($text, 'SLEEP_FOREVER')) {
        sleep(30);
    }
    $msgs = [];
    foreach (explode("\n", $text) as $i => $line) {
        if (str_contains($line, 'PHPSTAN_BAD')) {
            $msgs[] = ['message' => 'Call to an undefined method App\\Services\\PostService::phpstanBad().', 'line' => $i + 1, 'ignorable' => true, 'tip' => 'Learn more'];
        }
    }
    if (str_contains($text, 'LEGACY')) {
        $msgs[] = ['message' => 'Legacy debt.', 'line' => 1, 'ignorable' => true];
    }
    if ($msgs !== []) {
        $out['files'][realpath($f)] = ['errors' => count($msgs), 'messages' => $msgs];
    }
}
echo json_encode($out);
exit($out['files'] === [] ? 0 : 1);
PHP);
    // Pre-existing debt in the on-disk file must never block a commit.
    $svc = $dir . '/app/Services/PostService.php';
    file_put_contents($svc, str_replace('final readonly class', "// LEGACY\nfinal readonly class", (string) file_get_contents($svc)));
    $snap = T::import($dir);
    return [$dir, $snap];
}

return [
    'phpstan findings map to symbol and body line; on-disk debt is subtracted' => function () {
        [$dir, $snap] = phpstanRepo();
        T::true(Phpstan::available($dir), 'stub detected');
        $sv = T::sym($snap, 'PostService::publish');
        T::eq([], T::validate($snap, [$sv['symbol_id']]), 'legacy debt only: no diagnostics');
        $body = T::swap($sv['body'], '$post->save();', "\$post->save(); // PHPSTAN_BAD");
        $d = T::stage($snap, $sv['symbol_id'], $body);
        T::eq(1, count($d), T::messages($d));
        T::eq('phpstan: Call to an undefined method App\\Services\\PostService::phpstanBad().', $d[0]['message']);
        T::eq(substr_count(substr($body, 0, strpos($body, 'PHPSTAN_BAD')), "\n") + 1, $d[0]['line']);
        T::eq('Learn more', $d[0]['suggestion']);
    },
    'phpstan can be disabled and times out gracefully to tier 1' => function () {
        [$dir, $snap] = phpstanRepo();
        $sv = T::sym($snap, 'PostService::publish');
        putenv('SACE_PHP_PHPSTAN=0');
        try {
            T::eq([], T::stage($snap, $sv['symbol_id'], T::swap($sv['body'], '$post->save();', "\$post->save(); // PHPSTAN_BAD")));
        } finally {
            putenv('SACE_PHP_PHPSTAN');
        }
        putenv('SACE_PHP_PHPSTAN_TIMEOUT=1');
        try {
            $t = microtime(true);
            T::eq([], T::stage($snap, $sv['symbol_id'], T::swap($sv['body'], '$post->save();', "\$post->save(); // PHPSTAN_BAD SLEEP_FOREVER")));
            T::true(microtime(true) - $t < 10, 'timeout honoured');
        } finally {
            putenv('SACE_PHP_PHPSTAN_TIMEOUT');
        }
        Server::$repoRoot = realpath(T::FIXTURE);
    },
    'no phpstan, no tier 2' => function () {
        T::true(!Phpstan::available(realpath(T::FIXTURE)), 'fixture has no vendor/bin/phpstan');
        T::true(!Phpstan::available(null), 'no root');
    },
];
