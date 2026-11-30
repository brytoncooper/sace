<?php

declare(strict_types=1);

namespace Sace\PhpAdapter;

/**
 * Tier 2: PHPStan / Larastan on the projected overlay files.
 *
 * Runs only when the repo has `vendor/bin/phpstan` and a `phpstan.neon`, `phpstan.neon.dist` or
 * `phpstan.dist.neon`, and `$SACE_PHP_PHPSTAN` is not `0`/`off`. The edited files are written to
 * the scratch dir and analysed with the repo's own config from the repo root. Findings already
 * present on the unedited on-disk file (same message) are subtracted, so existing PHPStan debt
 * never blocks a commit; only findings inside checked symbols are reported. A timeout
 * (`$SACE_PHP_PHPSTAN_TIMEOUT`, default 60 s) or any failure silently falls back to Tier 1.
 */
final class Phpstan
{
    /** @var array<string, array> baseline cache: path|mtime|size => list of messages */
    private static array $baseline = [];

    public static function enabled(): bool
    {
        $v = getenv('SACE_PHP_PHPSTAN');
        return $v === false || !in_array(strtolower(trim($v)), ['0', 'off', 'false', 'no'], true);
    }

    public static function config(?string $root): ?string
    {
        if ($root === null) {
            return null;
        }
        foreach (['phpstan.neon', 'phpstan.neon.dist', 'phpstan.dist.neon'] as $f) {
            if (is_file($root . '/' . $f)) {
                return $root . '/' . $f;
            }
        }
        return null;
    }

    public static function available(?string $root): bool
    {
        return self::enabled() && $root !== null && is_file($root . '/vendor/bin/phpstan') && self::config($root) !== null;
    }

    /** @param list<string> $cids @param array<string, true> $checked @return list<array> */
    public static function check(View $view, array $cids, array $checked): array
    {
        $root = $view->repoRoot;
        if (!self::available($root)) {
            return [];
        }
        $files = [];
        $projections = [];
        foreach ($cids as $cid) {
            $path = (string) $view->containers[$cid]['path_meta'];
            $proj = $view->project($cid);
            $projections[$path] = $proj;
            $written = Scratch::write('phpstan', $path, $proj['text']);
            $files[$path] = realpath($written) ?: $written;
        }
        $overlay = self::run($root, array_values($files));
        if ($overlay === null) {
            return [];
        }
        Validator::$lastPhpstan = true;
        $byAbs = array_flip($files);
        $diags = [];
        foreach ($overlay as $abs => $errors) {
            $path = $byAbs[$abs] ?? $byAbs[realpath($abs) ?: $abs] ?? null;
            if ($path === null) {
                continue;
            }
            $base = self::baselineFor($root, $path);
            $lines = new LineIndex($projections[$path]['text']);
            foreach ($errors as $err) {
                $key = array_search($err['message'], $base, true);
                if ($key !== false) {
                    unset($base[$key]);
                    continue;
                }
                foreach ($projections[$path]['maps'] as $entry) {
                    $start = $lines->lineOf($entry['start_byte']);
                    $end = $lines->lineOf(max($entry['start_byte'], $entry['end_byte'] - 1));
                    if ($err['line'] >= $start && $err['line'] <= $end) {
                        if ($entry['symbol_id'] !== null && isset($checked[$entry['symbol_id']])) {
                            $diags[] = ['symbol_id' => $entry['symbol_id'], 'line' => $err['line'] - $start + 1, 'message' => 'phpstan: ' . $err['message'], 'suggestion' => $err['tip'] ?? null];
                        }
                        break;
                    }
                }
            }
        }
        foreach ($files as $abs) {
            @unlink($abs);
        }
        return $diags;
    }

    /** @return list<string> messages PHPStan already reports for the on-disk file */
    private static function baselineFor(string $root, string $path): array
    {
        $abs = $root . '/' . $path;
        if (!is_file($abs)) {
            return [];
        }
        $key = $path . '|' . filemtime($abs) . '|' . filesize($abs);
        if (!isset(self::$baseline[$key])) {
            $res = self::run($root, [$abs]);
            $msgs = [];
            foreach ($res ?? [] as $errors) {
                foreach ($errors as $e) {
                    $msgs[] = $e['message'];
                }
            }
            self::$baseline[$key] = $msgs;
        }
        return self::$baseline[$key];
    }

    /** @return ?array<string, list<array{line: int, message: string, tip?: string}>> absolute file => errors */
    private static function run(string $root, array $files): ?array
    {
        $timeout = (int) (getenv('SACE_PHP_PHPSTAN_TIMEOUT') ?: 60);
        $cmd = array_merge(
            [Lint::binary(), $root . '/vendor/bin/phpstan', 'analyse', '--error-format=json', '--no-progress', '--no-interaction', '-c', (string) self::config($root)],
            $files,
        );
        $proc = proc_open($cmd, [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes, $root);
        if (!is_resource($proc)) {
            return null;
        }
        stream_set_blocking($pipes[1], false);
        stream_set_blocking($pipes[2], false);
        $out = '';
        $deadline = microtime(true) + $timeout;
        while (true) {
            $out .= (string) stream_get_contents($pipes[1]);
            stream_get_contents($pipes[2]);
            $status = proc_get_status($proc);
            if (!$status['running']) {
                $out .= (string) stream_get_contents($pipes[1]);
                break;
            }
            if (microtime(true) > $deadline) {
                proc_terminate($proc, 9);
                Server::log("phpstan timed out after {$timeout}s; using Tier 1 only");
                fclose($pipes[1]);
                fclose($pipes[2]);
                proc_close($proc);
                return null;
            }
            usleep(20000);
        }
        fclose($pipes[1]);
        fclose($pipes[2]);
        proc_close($proc);
        $start = strpos($out, '{');
        $json = $start === false ? null : json_decode(substr($out, $start), true);
        if (!is_array($json) || !isset($json['files'])) {
            Server::log('phpstan produced no JSON report; using Tier 1 only');
            return null;
        }
        $res = [];
        foreach ((array) $json['files'] as $file => $data) {
            foreach ((array) ($data['messages'] ?? []) as $m) {
                if (($m['ignorable'] ?? true) === false && str_contains((string) ($m['message'] ?? ''), 'Internal error')) {
                    continue;
                }
                $res[(string) $file][] = ['line' => (int) ($m['line'] ?? 1), 'message' => (string) ($m['message'] ?? ''), 'tip' => $m['tip'] ?? null];
            }
        }
        return $res;
    }
}
