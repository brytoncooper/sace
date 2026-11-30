<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/** `php -l` on a projected file written into the per-process scratch dir. */
final class Lint
{
    /** @var array<string, ?array> sha256(text) => result */
    private static array $cache = [];

    /** Path of the PHP binary used for `php -l` (`$SACE_PHP_BINARY`, else the running interpreter). */
    public static function binary(): string
    {
        $env = getenv('SACE_PHP_BINARY');
        return $env !== false && $env !== '' ? $env : PHP_BINARY;
    }

    /**
     * Compile errors `php -l` reports that the parser did not (duplicate methods, abstract
     * methods in a concrete class, ...). The running PHP may be older than the project's:
     * `php -l` parse errors are ignored because `nikic/php-parser` (newest grammar) already
     * accepted the file, and a compile error is reported only when the unedited on-disk file
     * compiles cleanly under the same binary (so it is the edit, not the PHP version).
     *
     * @return ?array{line: int, message: string} null when the file compiles
     */
    public static function check(string $relPath, string $text, ?string $diskFile = null): ?array
    {
        $res = self::lint($relPath, $text);
        if ($res === null || $res['kind'] === 'parse') {
            return null;
        }
        if ($diskFile !== null && is_file($diskFile)) {
            $disk = self::lint($relPath, (string) @file_get_contents($diskFile));
            if ($disk !== null) {
                return null;
            }
        }
        return ['line' => $res['line'], 'message' => $res['message']];
    }

    /** @return ?array{kind: string, line: int, message: string} */
    private static function lint(string $relPath, string $text): ?array
    {
        $key = Model::sha256($text);
        if (array_key_exists($key, self::$cache)) {
            return self::$cache[$key];
        }
        $file = Scratch::write('lint', $relPath, $text);
        $cmd = [self::binary(), '-n', '-d', 'display_errors=stdout', '-d', 'error_reporting=-1', '-d', 'log_errors=0', '-l', $file];
        $proc = proc_open($cmd, [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
        if (!is_resource($proc)) {
            return null; // cannot lint: fail open
        }
        $out = stream_get_contents($pipes[1]) . stream_get_contents($pipes[2]);
        fclose($pipes[1]);
        fclose($pipes[2]);
        $code = proc_close($proc);
        @unlink($file);
        if ($code === 0) {
            return self::$cache[$key] = null;
        }
        $result = ['kind' => 'parse', 'line' => 1, 'message' => 'php -l failed'];
        foreach (preg_split('/\R/', $out) ?: [] as $line) {
            if (preg_match('/^(?:PHP )?(Parse|Fatal) error:\s*(.*?) in .* on line (\d+)/', trim($line), $m)) {
                $result = ['kind' => strtolower($m[1]), 'line' => (int) $m[3], 'message' => 'php -l: ' . strtolower($m[1]) . ' error: ' . $m[2]];
                break;
            }
        }
        return self::$cache[$key] = $result;
    }
}
