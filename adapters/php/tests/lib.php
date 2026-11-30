<?php

declare(strict_types=1);

require dirname(__DIR__) . '/vendor/autoload.php';

use Sace\PhpAdapter\Importer;
use Sace\PhpAdapter\Model;
use Sace\PhpAdapter\Server;
use Sace\PhpAdapter\Validator;
use Sace\PhpAdapter\View;

ini_set('memory_limit', '-1');
set_error_handler(static function (int $severity, string $message, string $file, int $line): bool {
    if (!(error_reporting() & $severity)) {
        return false;
    }
    throw new ErrorException($message, 0, $severity, $file, $line);
});
putenv('SACE_RESPECT_GITIGNORE=0');
putenv('SACE_PHP_SCRATCH_DIR=' . __DIR__ . '/.tmp/scratch');

final class AssertionFailed extends RuntimeException
{
}

/** Assertions and fixtures shared by every suite. */
final class T
{
    public const FIXTURE = __DIR__ . '/fixtures/laravel-app';
    private static array $temps = [];

    public static function eq(mixed $expected, mixed $actual, string $msg = ''): void
    {
        if ($expected !== $actual) {
            throw new AssertionFailed(($msg !== '' ? $msg . ': ' : '') . 'expected ' . self::show($expected) . ', got ' . self::show($actual));
        }
    }

    public static function true(bool $cond, string $msg): void
    {
        if (!$cond) {
            throw new AssertionFailed($msg);
        }
    }

    public static function contains(string $needle, string $haystack, string $msg = ''): void
    {
        if (!str_contains($haystack, $needle)) {
            throw new AssertionFailed(($msg !== '' ? $msg . ': ' : '') . 'expected to find ' . self::show($needle) . ' in ' . self::show($haystack));
        }
    }

    public static function notContains(string $needle, string $haystack, string $msg = ''): void
    {
        if (str_contains($haystack, $needle)) {
            throw new AssertionFailed(($msg !== '' ? $msg . ': ' : '') . 'did not expect ' . self::show($needle) . ' in ' . self::show($haystack));
        }
    }

    public static function show(mixed $v): string
    {
        $s = json_encode($v, JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_PARTIAL_OUTPUT_ON_ERROR);
        return strlen((string) $s) > 1500 ? substr((string) $s, 0, 1500) . '...' : (string) $s;
    }

    public static function tempDir(string $tag): string
    {
        $dir = __DIR__ . '/.tmp/' . $tag . '-' . getmypid() . '-' . count(self::$temps);
        self::rm($dir);
        mkdir($dir, 0777, true);
        self::$temps[] = $dir;
        return $dir;
    }

    public static function cleanupTemp(): void
    {
        foreach (self::$temps as $d) {
            self::rm($d);
        }
        self::rm(__DIR__ . '/.tmp');
    }

    public static function rm(string $path): void
    {
        if (is_link($path) || is_file($path)) {
            @unlink($path);
            return;
        }
        if (!is_dir($path)) {
            return;
        }
        foreach (scandir($path) ?: [] as $e) {
            if ($e !== '.' && $e !== '..') {
                self::rm($path . '/' . $e);
            }
        }
        @rmdir($path);
    }

    public static function copyTree(string $from, string $to): void
    {
        $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($from, FilesystemIterator::SKIP_DOTS), RecursiveIteratorIterator::SELF_FIRST);
        @mkdir($to, 0777, true);
        foreach ($it as $file) {
            $dest = $to . '/' . substr($file->getPathname(), strlen($from) + 1);
            if ($file->isDir()) {
                @mkdir($dest, 0777, true);
            } else {
                copy($file->getPathname(), $dest);
            }
        }
    }

    /** A repo with a Laravel-style `composer.json` plus `$files`. */
    public static function repo(array $files, ?array $psr4 = null): string
    {
        $dir = self::tempDir('repo');
        $psr4 ??= ['App\\' => 'app/', 'Database\\Factories\\' => 'database/factories/', 'Tests\\' => 'tests/'];
        file_put_contents($dir . '/composer.json', json_encode(['autoload' => ['psr-4' => $psr4]], JSON_UNESCAPED_SLASHES | JSON_PRETTY_PRINT));
        foreach ($files as $rel => $text) {
            @mkdir(dirname($dir . '/' . $rel), 0777, true);
            file_put_contents($dir . '/' . $rel, $text);
        }
        return $dir;
    }

    /** Import a repo exactly like `import_repo` and decode it as the wire JSON SACE would send back. */
    public static function import(string $root): array
    {
        Server::$repoRoot = rtrim((string) realpath($root), '/');
        return self::wire(Importer::importRepo($root));
    }

    public static function wire(array $snapshot): array
    {
        return json_decode(Model::canonicalJson($snapshot), true);
    }

    public static function fixture(): array
    {
        static $snap = null;
        return $snap ??= self::import(self::FIXTURE);
    }

    public static function sym(array $snap, string $displayName, ?string $pathSuffix = null): array
    {
        foreach ($snap['symbols'] as $sv) {
            if ($sv['display_name'] !== $displayName) {
                continue;
            }
            if ($pathSuffix !== null && !str_ends_with($snap['containers'][$sv['container_id']]['path_meta'], $pathSuffix)) {
                continue;
            }
            return $sv;
        }
        throw new AssertionFailed("symbol {$displayName} not found");
    }

    /** Overlay: replace a symbol's body (rehashed like the engine does). */
    public static function withBody(array $snap, string $sid, string $body): array
    {
        $snap['symbols'][$sid]['body'] = $body;
        $snap['symbols'][$sid] = Model::finalizeSymbol($snap['symbols'][$sid]);
        return $snap;
    }

    /** Engine-like stage: re-analyze refs + contract, then validate the given ids (default: the symbol). */
    public static function stage(array $snap, string $sid, string $body, ?array $check = null, ?string $root = null): array
    {
        $snap = self::withBody($snap, $sid, $body);
        $a = Server::analyzeSymbol($snap, $sid);
        $snap['symbols'][$sid]['refs'] = $a['refs'];
        $snap['symbols'][$sid]['contract'] = $a['contract'];
        $snap['symbols'][$sid] = Model::finalizeSymbol($snap['symbols'][$sid]);
        return self::validate($snap, $check ?? [$sid], $root);
    }

    public static function validate(array $snap, array $ids, ?string $root = null): array
    {
        return (new Validator(new View($snap, $root ?? Server::$repoRoot)))->run($ids);
    }

    public static function messages(array $diags): string
    {
        return implode("\n", array_map(static fn ($d) => $d['symbol_id'] . ':' . $d['line'] . ' ' . $d['message'], $diags));
    }

    /** Replace `$old` by `$new` exactly once. */
    public static function swap(string $text, string $old, string $new): string
    {
        $pos = strpos($text, $old);
        if ($pos === false) {
            throw new AssertionFailed('swap: ' . self::show($old) . ' not found');
        }
        return substr($text, 0, $pos) . $new . substr($text, $pos + strlen($old));
    }

    /** Edges of a symbol as `short-target:Kind` strings. */
    public static function edges(array $sv): array
    {
        return array_map(static fn ($e) => preg_replace('/^sym_php_/', '', $e['to']) . ':' . $e['kind'], $sv['refs']);
    }
}
