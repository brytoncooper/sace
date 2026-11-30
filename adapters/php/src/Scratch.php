<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * Per-process scratch directory for `php -l` and PHPStan overlays:
 * `<base>/scratch-<repo_hash>-<pid>`, where `<base>` is `$SACE_PHP_SCRATCH_DIR` or
 * `<tmp>/sace-adapter-php`. Created lazily, removed on stdin EOF, and directories left behind by
 * dead processes are swept at startup. Two adapter processes never share one.
 */
final class Scratch
{
    private static ?string $dir = null;

    public static function base(): string
    {
        $env = getenv('SACE_PHP_SCRATCH_DIR');
        if ($env !== false && $env !== '') {
            return rtrim($env, '/');
        }
        return rtrim(sys_get_temp_dir(), '/') . '/sace-adapter-php';
    }

    public static function dir(): string
    {
        if (self::$dir !== null && is_dir(self::$dir)) {
            return self::$dir;
        }
        $hash = substr(Model::sha256((string) Server::repoRoot()), 0, 12);
        $dir = self::base() . '/scratch-' . $hash . '-' . getmypid();
        if (!is_dir($dir) && !@mkdir($dir, 0700, true) && !is_dir($dir)) {
            throw new \RuntimeException("cannot create scratch dir {$dir}");
        }
        return self::$dir = $dir;
    }

    /** Write `$text` at `<scratch>/<sub>/<rel>` and return the absolute path. */
    public static function write(string $sub, string $rel, string $text): string
    {
        $path = self::dir() . '/' . $sub . '/' . ltrim($rel, '/');
        $parent = dirname($path);
        if (!is_dir($parent)) {
            @mkdir($parent, 0700, true);
        }
        file_put_contents($path, $text);
        return $path;
    }

    public static function cleanup(): void
    {
        if (self::$dir !== null) {
            self::rmTree(self::$dir);
            self::$dir = null;
        }
    }

    public static function sweepStale(): void
    {
        $base = self::base();
        foreach (glob($base . '/scratch-*-*', GLOB_ONLYDIR) ?: [] as $dir) {
            if (!preg_match('/-(\d+)$/', $dir, $m)) {
                continue;
            }
            $pid = (int) $m[1];
            if ($pid === getmypid()) {
                continue;
            }
            $alive = function_exists('posix_kill') ? @posix_kill($pid, 0) : true;
            if (!$alive) {
                self::rmTree($dir);
            }
        }
    }

    public static function rmTree(string $dir): void
    {
        if (!@is_dir($dir) || @is_link($dir)) {
            @unlink($dir);
            return;
        }
        foreach (@scandir($dir) ?: [] as $e) {
            if ($e !== '.' && $e !== '..') {
                self::rmTree($dir . '/' . $e);
            }
        }
        @rmdir($dir);
    }
}
