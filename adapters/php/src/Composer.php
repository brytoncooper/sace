<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * `composer.json` PSR-4 map (`autoload.psr-4` + `autoload-dev.psr-4`) of one repository.
 *
 * Cached per repo root together with the fingerprint of the file it came from, and refreshed
 * whenever that file changes on disk (`refreshIfChanged`), so an edited `composer.json` takes
 * effect on the next RPC without restarting the sidecar.
 */
final class Composer
{
    /**
     * @var array<string, array{map: array<string, list<string>>, seen: array<string, array{stat: list<bool|int>, sha: ?string, at: int}>}>
     *   repo root => PSR-4 map (`[prefix => [dir, ...]]`) and the fingerprint of its `composer.json`
     */
    private static array $cache = [];

    /** Watched-file content reads so far (`watch`, `stale`, `loadPsr4`): tests assert the fast path does none. */
    public static int $reads = 0;

    /**
     * Composer package root of repo-relative `$relPath`: the nearest directory at or above the
     * file's own that holds a `composer.json`, never above `$root`. Returned repo-relative with a
     * trailing `/` (`packages/billing/`), '' for the repo root itself, and null when there is no
     * `composer.json` anywhere up the chain (or no root to look under).
     *
     * This is how monorepos of any framework (Laravel, Symfony, Drupal, plain Composer
     * workspaces) are split into packages: each `composer.json` owns the files below it up to
     * the next nested one.
     */
    public static function packageRoot(?string $root, string $relPath): ?string
    {
        if ($root === null || $root === '') {
            return null;
        }
        $root = rtrim($root, '/');
        $dir = dirname($relPath);
        while (true) {
            $dir = $dir === '.' || $dir === '/' ? '' : $dir;
            if (is_file(($dir === '' ? $root : $root . '/' . $dir) . '/composer.json')) {
                return $dir === '' ? '' : $dir . '/';
            }
            if ($dir === '') {
                return null;
            }
            $dir = dirname($dir);
        }
    }

    /**
     * Namespace prefix (with trailing `\`) => repo-relative directories (no trailing `/`),
     * longest prefix first. Empty when there is no readable `composer.json`.
     *
     * @return array<string, list<string>>
     */
    public static function psr4(?string $root): array
    {
        if ($root === null || $root === '') {
            return [];
        }
        $root = rtrim($root, '/');
        if (!isset(self::$cache[$root])) {
            self::$cache[$root] = self::loadPsr4($root, null);
        } else {
            self::refreshIfChanged($root);
        }
        return self::$cache[$root]['map'];
    }

    /** @var array<string, array{psr4: array<string, list<string>>, classmap: array<string, true>, seen: array<string, array{stat: list<bool|int>, sha: ?string, at: int}>}> */
    private static array $vendor = [];

    /**
     * Does the installed `vendor/` provide `$fqcn`? Reads Composer's generated
     * `vendor/composer/autoload_psr4.php` and `autoload_classmap.php` as data (parsed, never
     * executed) and checks the mapped file exists.
     */
    public static function vendorHasClass(string $root, string $fqcn): bool
    {
        $fqcn = ltrim($fqcn, '\\');
        $root = rtrim($root, '/');
        $v = self::$vendor[$root] ??= self::loadVendor($root);
        if (isset($v['classmap'][strtolower($fqcn)])) {
            return true;
        }
        foreach ($v['psr4'] as $prefix => $dirs) {
            if ($prefix !== '' && strncmp($fqcn, $prefix, strlen($prefix)) !== 0) {
                continue;
            }
            $rel = str_replace('\\', '/', substr($fqcn, strlen($prefix))) . '.php';
            foreach ($dirs as $dir) {
                if (is_file($dir . '/' . $rel)) {
                    return true;
                }
            }
        }
        return false;
    }

    private static function loadVendor(string $root): array
    {
        $base = $root . '/vendor/composer';
        // Fingerprinted BEFORE reading: a write racing this load shows up as a change next time.
        $seen = self::watch([$root . '/composer.lock', $base . '/autoload_psr4.php', $base . '/autoload_classmap.php']);
        $out = ['psr4' => [], 'classmap' => [], 'seen' => $seen];
        $vars = ['vendorDir' => $root . '/vendor', 'baseDir' => $root];
        foreach (['autoload_psr4.php' => 'psr4', 'autoload_classmap.php' => 'classmap'] as $file => $kind) {
            $path = $base . '/' . $file;
            if (!is_file($path)) {
                continue;
            }
            try {
                $stmts = Parsing::parser()->parse((string) file_get_contents($path)) ?? [];
            } catch (\Throwable) {
                continue;
            }
            $finder = new \PhpParser\NodeFinder();
            $ret = $finder->findFirstInstanceOf($stmts, \PhpParser\Node\Stmt\Return_::class);
            if (!$ret instanceof \PhpParser\Node\Stmt\Return_ || !$ret->expr instanceof \PhpParser\Node\Expr\Array_) {
                continue;
            }
            foreach ($ret->expr->items as $item) {
                if ($item === null || !$item->key instanceof \PhpParser\Node\Scalar\String_) {
                    continue;
                }
                $key = $item->key->value;
                if ($kind === 'classmap') {
                    $out['classmap'][strtolower($key)] = true;
                    continue;
                }
                $dirs = [];
                $values = $item->value instanceof \PhpParser\Node\Expr\Array_ ? array_map(static fn ($i) => $i?->value, $item->value->items) : [$item->value];
                foreach ($values as $val) {
                    $dir = self::evalPath($val, $vars);
                    if ($dir !== null) {
                        $dirs[] = $dir;
                    }
                }
                $out['psr4'][$key] = $dirs;
            }
        }
        return $out;
    }

    /** `$vendorDir . '/x/src'` style path expressions from Composer's generated files. */
    private static function evalPath(?\PhpParser\Node $e, array $vars): ?string
    {
        if ($e instanceof \PhpParser\Node\Scalar\String_) {
            return $e->value;
        }
        if ($e instanceof \PhpParser\Node\Expr\Variable && is_string($e->name)) {
            return $vars[$e->name] ?? null;
        }
        if ($e instanceof \PhpParser\Node\Expr\BinaryOp\Concat) {
            $l = self::evalPath($e->left, $vars);
            $r = self::evalPath($e->right, $vars);
            return $l !== null && $r !== null ? $l . $r : null;
        }
        return null;
    }

    public static function forget(?string $root): void
    {
        $root = rtrim((string) $root, '/');
        unset(self::$cache[$root], self::$vendor[$root]);
    }

    /**
     * Reload what changed on disk since it was cached: the PSR-4 map when `composer.json` changed,
     * the vendor autoload map when `composer.lock` or `vendor/composer/autoload_*.php` did. Unchanged
     * files cost one `stat` each and no read. Called on every repo-bound RPC (`Server::dispatch`).
     * Returns whether anything was reloaded or dropped.
     */
    public static function refreshIfChanged(?string $root): bool
    {
        if ($root === null || $root === '') {
            return false;
        }
        $root = rtrim($root, '/');
        $changed = false;
        if (isset(self::$cache[$root]) && self::stale(self::$cache[$root]['seen'])) {
            self::$cache[$root] = self::loadPsr4($root, self::$cache[$root]['map']);
            $changed = true;
        }
        if (isset(self::$vendor[$root]) && self::stale(self::$vendor[$root]['seen'])) {
            unset(self::$vendor[$root]); // reloaded lazily by the next `vendorHasClass`
            $changed = true;
        }
        return $changed;
    }

    /**
     * Parse `composer.json` of `$root`. A corrupt or half-written file (invalid JSON, e.g. an
     * editor mid-save) keeps `$previous`, the last good map, and is logged; its fingerprint is
     * still recorded, so the next write of the file triggers a fresh parse.
     *
     * @param ?array<string, list<string>> $previous
     * @return array{map: array<string, list<string>>, seen: array<string, array{stat: list<bool|int>, sha: ?string, at: int}>}
     */
    private static function loadPsr4(string $root, ?array $previous): array
    {
        $file = $root . '/composer.json';
        $stat = self::statOf($file);
        $text = $stat[0] ? self::readWatched($file) : null;
        $seen = [$file => ['stat' => $stat, 'sha' => $text === null ? null : hash('sha256', $text), 'at' => time()]];
        if ($text === null) {
            return ['map' => [], 'seen' => $seen];
        }
        $json = json_decode($text, true);
        if (!is_array($json)) {
            fwrite(\STDERR, "[sace-adapter-php] {$file} is not valid JSON (" . json_last_error_msg() . '); ' . ($previous !== null ? 'keeping the last good PSR-4 map' : 'no PSR-4 map') . "\n");
            return ['map' => $previous ?? [], 'seen' => $seen];
        }
        $map = [];
        foreach (['autoload', 'autoload-dev'] as $section) {
            $psr4 = $json[$section]['psr-4'] ?? [];
            if (!is_array($psr4)) {
                continue;
            }
            foreach ($psr4 as $prefix => $dirs) {
                $prefix = trim((string) $prefix, '\\');
                $prefix = $prefix === '' ? '' : $prefix . '\\';
                foreach ((array) $dirs as $dir) {
                    $dir = trim(str_replace('\\', '/', (string) $dir), '/');
                    if (str_starts_with($dir, './')) {
                        $dir = substr($dir, 2);
                    }
                    $map[$prefix][] = $dir === '.' ? '' : $dir;
                }
            }
        }
        uksort($map, static fn ($a, $b) => strlen($b) <=> strlen($a) ?: strcmp($a, $b));
        return ['map' => $map, 'seen' => $seen];
    }

    /**
     * Fingerprint `$files` (absolute paths, existing or not) for a later `stale` check, shared with
     * `RoutePrefixes`. A fingerprint is the `stat` (exists, mtime, size, inode, ctime), the content
     * sha256 and the time it was taken.
     *
     * @param list<string> $files
     * @return array<string, array{stat: list<bool|int>, sha: ?string, at: int}>
     */
    public static function watch(array $files): array
    {
        $out = [];
        foreach ($files as $file) {
            $stat = self::statOf($file);
            $text = $stat[0] ? self::readWatched($file) : null;
            $out[$file] = ['stat' => $stat, 'sha' => $text === null ? null : hash('sha256', $text), 'at' => time()];
        }
        return $out;
    }

    /**
     * Has any file of `$watch` been created, deleted or rewritten? Fast path: an unchanged `stat`
     * means unchanged, with no read. Only a changed `stat` (a `touch` alone is not a change), or a
     * "racily clean" one, compares the content sha256: PHP mtimes are whole seconds, so a
     * same-size rewrite within the second the fingerprint was taken would otherwise go unseen
     * (git's racy-index rule). Unchanged entries are re-fingerprinted in place.
     *
     * @param array<string, array{stat: list<bool|int>, sha: ?string, at: int}> $watch
     */
    public static function stale(array &$watch): bool
    {
        foreach ($watch as $file => $seen) {
            $stat = self::statOf($file);
            if ($stat === $seen['stat'] && (!$stat[0] || $stat[1] < $seen['at'])) {
                continue;
            }
            $text = $stat[0] ? self::readWatched($file) : null;
            $sha = $text === null ? null : hash('sha256', $text);
            if ($sha !== $seen['sha']) {
                return true;
            }
            $watch[$file] = ['stat' => $stat, 'sha' => $sha, 'at' => time()];
        }
        return false;
    }

    /** @return list<bool|int> `[exists, mtime, size, inode, ctime]`, never served from PHP's stat cache */
    private static function statOf(string $file): array
    {
        clearstatcache(true, $file);
        $st = @stat($file);
        if ($st === false || !is_file($file)) {
            return [false, 0, 0, 0, 0];
        }
        return [true, (int) $st['mtime'], (int) $st['size'], (int) $st['ino'], (int) $st['ctime']];
    }

    /** Content of a watched file, or null when it vanished or cannot be read (never throws). */
    private static function readWatched(string $file): ?string
    {
        self::$reads++;
        $text = @file_get_contents($file);
        return $text === false ? null : $text;
    }

    /** Is `$fqcn` inside one of the project's own PSR-4 namespaces? */
    public static function isProjectName(array $psr4, string $fqcn): bool
    {
        $fqcn = ltrim($fqcn, '\\');
        foreach ($psr4 as $prefix => $_) {
            if ($prefix !== '' && strncasecmp($fqcn, $prefix, strlen($prefix)) === 0) {
                return true;
            }
        }
        return false;
    }

    /** Repo-relative candidate files for a class under PSR-4. @return list<string> */
    public static function candidatePaths(array $psr4, string $fqcn): array
    {
        $fqcn = ltrim($fqcn, '\\');
        $out = [];
        foreach ($psr4 as $prefix => $dirs) {
            if ($prefix !== '' && strncmp($fqcn, $prefix, strlen($prefix)) !== 0) {
                continue;
            }
            $rel = str_replace('\\', '/', substr($fqcn, strlen($prefix))) . '.php';
            foreach ($dirs as $dir) {
                $out[] = $dir === '' ? $rel : $dir . '/' . $rel;
            }
        }
        return $out;
    }

    /** Namespace PSR-4 implies for a repo-relative `.php` path (null when no prefix maps it). */
    public static function namespaceForPath(array $psr4, string $relPath): ?string
    {
        $dirOfFile = dirname($relPath);
        $dirOfFile = $dirOfFile === '.' ? '' : $dirOfFile;
        $best = null;
        $bestLen = -1;
        foreach ($psr4 as $prefix => $dirs) {
            foreach ($dirs as $dir) {
                if ($dir !== '' && $dirOfFile !== $dir && !str_starts_with($dirOfFile . '/', $dir . '/')) {
                    continue;
                }
                if (strlen($dir) <= $bestLen) {
                    continue;
                }
                $sub = $dir === '' ? $dirOfFile : ltrim(substr($dirOfFile, strlen($dir)), '/');
                $ns = rtrim($prefix, '\\');
                if ($sub !== '') {
                    $ns = ($ns === '' ? '' : $ns . '\\') . str_replace('/', '\\', $sub);
                }
                $best = $ns;
                $bestLen = strlen($dir);
            }
        }
        return $best;
    }
}
