<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * Startup `memory_limit` policy. PHP's default 128M is too small for a 4,000+ file Laravel
 * monolith, so the sidecar raises the limit to `$SACE_PHP_MEMORY_LIMIT` (default `1024M`). It
 * only ever raises it: a higher limit, or `-1` (unlimited), set by the user is kept.
 */
final class MemoryLimit
{
    public const DEFAULT = '1024M';

    /**
     * The limit to set, or null to keep `$current`. Pure, so it is unit-testable.
     *
     * @param string $current the active `memory_limit` ini value
     * @param ?string $requested `$SACE_PHP_MEMORY_LIMIT` (null or '' = default)
     */
    public static function resolve(string $current, ?string $requested): ?string
    {
        $target = trim((string) $requested);
        if ($target === '' || self::bytes($target) === null) {
            $target = self::DEFAULT;
        }
        $have = self::bytes($current);
        if ($have === -1) {
            return null; // already unlimited
        }
        $want = self::bytes($target);
        if ($want === -1) {
            return '-1';
        }
        if ($have !== null && $have >= (int) $want) {
            return null; // never lower a limit the user set higher
        }
        return $target;
    }

    /** Apply the policy to this process. Returns the limit now in effect. */
    public static function apply(): string
    {
        $env = getenv('SACE_PHP_MEMORY_LIMIT');
        $next = self::resolve((string) ini_get('memory_limit'), $env === false ? null : $env);
        if ($next !== null) {
            ini_set('memory_limit', $next);
        }
        return (string) ini_get('memory_limit');
    }

    /** `128M` => 134217728, `2G` => 2147483648, `-1` (or any negative) => -1, garbage => null. */
    public static function bytes(string $value): ?int
    {
        $v = trim($value);
        if (!preg_match('/^(-?\d+)\s*([kmg]?)$/i', $v, $m)) {
            return null;
        }
        $n = (int) $m[1];
        if ($n < 0) {
            return -1;
        }
        return match (strtolower($m[2])) {
            'k' => $n * 1024,
            'm' => $n * 1024 * 1024,
            'g' => $n * 1024 * 1024 * 1024,
            default => $n,
        };
    }
}
