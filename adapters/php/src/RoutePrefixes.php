<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * URI and route-name prefix of every routes file in a repo, wherever the file lives.
 *
 * Modular and domain-driven Laravel apps keep route files outside `routes/`
 * (`app/Domains/X/routes.php`, `modules/Y/routes/api.php`) and register them from
 * `bootstrap/app.php` (`withRouting(web:, api:, apiPrefix:, then:, using:)`), from a
 * `*ServiceProvider` (`Route::prefix('api')->group(base_path(..))`, `loadRoutesFrom(..)`,
 * `$this->routes(fn)`), or from another routes file. Each registration is a rule
 * `{from, pattern, prefix, name}` (see `Routes::rules`), and a file's prefix is the prefix of the
 * file that registers it plus the rule's own. A file no rule matches gets the default
 * (`<app>routes/api.php` => `api`, else '').
 *
 * Paths are scoped to Laravel app roots (`appRoots`: every directory holding `bootstrap/app.php`,
 * plus the repo root). In a monorepo imported from its parent, `apps/api/routes/api.php` gets the
 * `api` default and `base_path('routes/x.php')` in `apps/api/` means `apps/api/routes/x.php`, the
 * same as when `apps/api` is imported on its own. Rules of one app never match another app's files.
 *
 * Rules are learned per repo root: from the imported sources at `import_repo`, or from disk the
 * first time a fresh process (a restart on an existing database) needs them. Closure slices
 * rarely contain `bootstrap/app.php`, so the prefix never depends on what a slice holds: a route
 * contract stays the same whichever symbols the engine sends along.
 *
 * The table is dropped (and relearned from disk on next use) when the `bootstrap/app.php` or
 * `composer.lock` of any app root, or any file a rule came from, changes on disk
 * (`refreshIfChanged`). A file that starts registering routes without any of those changing is
 * only seen by the next `import_repo`.
 */
final class RoutePrefixes
{
    /** @var array<string, array{apps: list<string>, rules: list<array{from: string, pattern: string, prefix: string, name: string}>, memo: array<string, array{prefix: string, name: string}>, seen: array<string, array{stat: list<bool|int>, sha: ?string, at: int}>}> */
    private static array $byRoot = [];

    /** @param array<string, string> $sources repo-relative path => source */
    public static function seed(?string $root, array $sources): void
    {
        $apps = self::appRoots(array_keys($sources));
        $rules = [];
        foreach ($sources as $rel => $src) {
            if (self::candidate((string) $src)) {
                array_push($rules, ...self::rulesOf((string) $rel, (string) $src, self::appOf($apps, (string) $rel)));
            }
        }
        self::$byRoot[(string) $root] = ['apps' => $apps, 'rules' => $rules, 'memo' => [], 'seen' => self::watch($root, $rules, $apps)];
    }

    /**
     * Drop the table of `$root` when a file it was learned from changed on disk (one `stat` per
     * watched file otherwise); the next `for` relearns it. Returns whether it was dropped.
     */
    public static function refreshIfChanged(?string $root): bool
    {
        $key = (string) $root;
        if (!isset(self::$byRoot[$key]) || !Composer::stale(self::$byRoot[$key]['seen'])) {
            return false;
        }
        unset(self::$byRoot[$key]);
        return true;
    }

    /**
     * Fingerprints of what the rules of `$root` depend on: `bootstrap/app.php` and `composer.lock`
     * (installed packages and their providers) of every app root, and every file a rule came from.
     *
     * @param list<array{from: string}> $rules
     * @param list<string> $apps app roots (`appRoots`)
     */
    private static function watch(?string $root, array $rules, array $apps = ['']): array
    {
        if ($root === null || $root === '' || !is_dir($root)) {
            return [];
        }
        $base = rtrim($root, '/') . '/';
        $files = [];
        foreach ($apps as $app) {
            $files[$base . $app . 'bootstrap/app.php'] = true;
            $files[$base . $app . 'composer.lock'] = true;
        }
        foreach ($rules as $r) {
            $files[$base . $r['from']] = true;
        }
        return Composer::watch(array_keys($files));
    }

    public static function forget(?string $root): void
    {
        unset(self::$byRoot[(string) $root]);
    }

    /**
     * Laravel app roots among repo-relative `$paths`, as directory prefixes (`apps/api/`), longest
     * first and always ending with '' (the import root itself). An app root is a directory that
     * holds `bootstrap/app.php`: importing a monorepo parent (`repo/`) then scopes `base_path()`,
     * `app_path()` and the default `routes/api.php` prefix to `apps/api/` exactly as importing
     * `repo/apps/api` does, and two apps never share a default. A directory with only `routes/`
     * or a `composer.json` (a package, a module) is not an app root: its routes are registered by
     * some app's provider, and `base_path()` there means that app's root.
     *
     * @param iterable<string> $paths
     * @return list<string>
     */
    public static function appRoots(iterable $paths): array
    {
        $apps = [];
        foreach ($paths as $rel) {
            $rel = (string) $rel;
            if (str_ends_with($rel, '/bootstrap/app.php')) {
                $apps[substr($rel, 0, -strlen('bootstrap/app.php'))] = true;
            }
        }
        $out = array_map('strval', array_keys($apps));
        usort($out, static fn (string $a, string $b) => strlen($b) <=> strlen($a) ?: strcmp($a, $b));
        $out[] = '';
        return $out;
    }

    /**
     * The app root (one of `appRoots`, longest first) the repo-relative `$path` belongs to.
     *
     * @param list<string> $apps
     */
    public static function appOf(array $apps, string $path): string
    {
        foreach ($apps as $app) {
            if ($app === '' || str_starts_with($path, $app)) {
                return $app;
            }
        }
        return '';
    }

    /** Cheap text filter: can this file register a routes file? */
    public static function candidate(string $src): bool
    {
        return stripos($src, 'route') !== false
            && preg_match('/loadRoutesFrom|withRouting|\bgroup\s*\(|\b(require|include)(_once)?\b/i', $src) === 1;
    }

    /** @return list<array{from: string, pattern: string, prefix: string, name: string}> */
    private static function rulesOf(string $rel, string $src, string $app = ''): array
    {
        $parsed = Parsing::parseResolved($src);
        if ($parsed['error'] !== null) {
            return [];
        }
        $out = [];
        foreach (Routes::rules($parsed['stmts'], $rel, $app) as $r) {
            $out[] = ['from' => $rel] + $r;
        }
        return $out;
    }

    /** @return list<array{from: string, pattern: string, prefix: string, name: string}> */
    public static function rules(?string $root): array
    {
        return self::load($root)['rules'];
    }

    private static function load(?string $root): array
    {
        $key = (string) $root;
        if (!isset(self::$byRoot[$key])) {
            $rules = [];
            $apps = [''];
            if ($root !== null && $root !== '' && is_dir($root)) {
                $files = Importer::collectFiles($root);
                $apps = self::appRoots($files);
                foreach ($files as $rel) {
                    $src = (string) @file_get_contents($root . '/' . $rel);
                    if (self::candidate($src)) {
                        array_push($rules, ...self::rulesOf($rel, $src, self::appOf($apps, $rel)));
                    }
                }
            }
            self::$byRoot[$key] = ['apps' => $apps, 'rules' => $rules, 'memo' => [], 'seen' => self::watch($root, $rules, $apps)];
        }
        return self::$byRoot[$key];
    }

    /** @return array{prefix: string, name: string} */
    public static function for(?string $root, string $path): array
    {
        self::load($root);
        return self::resolve((string) $root, $path, []);
    }

    /** @param list<string> $stack files being resolved (cycle guard) */
    private static function resolve(string $key, string $path, array $stack): array
    {
        if (isset(self::$byRoot[$key]['memo'][$path])) {
            return self::$byRoot[$key]['memo'][$path];
        }
        $exact = null;
        $glob = null;
        foreach (self::$byRoot[$key]['rules'] as $r) {
            if ($r['from'] === $path) {
                continue;
            }
            if ($r['pattern'] === $path) {
                $exact ??= $r;
            } elseif ($glob === null && strpbrk($r['pattern'], '*?[') !== false && fnmatch($r['pattern'], $path, FNM_PATHNAME)) {
                $glob = $r;
            }
        }
        $rule = $exact ?? $glob;
        if ($rule === null) {
            $out = ['prefix' => Routes::filePrefix($path, self::appOf(self::$byRoot[$key]['apps'] ?? [''], $path)), 'name' => ''];
        } else {
            $base = in_array($rule['from'], $stack, true) || count($stack) > 16
                ? ['prefix' => '', 'name' => '']
                : self::resolve($key, $rule['from'], [...$stack, $path]);
            $out = [
                'prefix' => trim(Routes::joinUri($base['prefix'], $rule['prefix']), '/'),
                'name' => $base['name'] . $rule['name'],
            ];
        }
        return self::$byRoot[$key]['memo'][$path] = $out;
    }
}
