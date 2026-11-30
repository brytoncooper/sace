<?php

declare(strict_types=1);

/*
 * Dependency-free test runner: `php tests/run.php [filter]` (or `composer test`).
 * Every tests/unit/*Test.php file returns an array of test name => closure.
 */

require __DIR__ . '/lib.php';

$filter = $argv[1] ?? '';
$files = glob(__DIR__ . '/unit/*Test.php') ?: [];
sort($files);
$passed = 0;
$failed = [];
$start = microtime(true);
foreach ($files as $file) {
    $suite = basename($file, '.php');
    $tests = require $file;
    foreach ($tests as $name => $fn) {
        $full = "{$suite}::{$name}";
        if ($filter !== '' && !str_contains($full, $filter)) {
            continue;
        }
        try {
            $fn();
            $passed++;
            echo '.';
        } catch (Throwable $e) {
            $failed[] = [$full, $e];
            echo 'F';
        }
    }
}
echo "\n";
foreach ($failed as [$name, $e]) {
    echo "\nFAIL {$name}\n  " . get_class($e) . ': ' . $e->getMessage() . "\n  at " . $e->getFile() . ':' . $e->getLine() . "\n";
}
T::cleanupTemp();
printf("\n%d passed, %d failed (%.2fs)\n", $passed, count($failed), microtime(true) - $start);
exit($failed === [] ? 0 : 1);
