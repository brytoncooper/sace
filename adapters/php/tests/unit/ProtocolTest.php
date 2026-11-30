<?php

declare(strict_types=1);

use Sace\PhpAdapter\Model;
use Sace\PhpAdapter\Server;

/** Run the real sidecar binary on newline-delimited requests; returns [responses, stderr, scratch base]. */
function sidecar(array $requests, array $env = []): array
{
    $bin = dirname(__DIR__, 2) . '/bin/sace-adapter-php';
    $scratch = T::tempDir('sidecar-scratch');
    $env = $env + ['SACE_PHP_SCRATCH_DIR' => $scratch, 'SACE_REPO_ROOT' => realpath(T::FIXTURE), 'PATH' => (string) getenv('PATH')];
    $proc = proc_open([PHP_BINARY, $bin], [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes, null, $env);
    foreach ($requests as $r) {
        fwrite($pipes[0], (is_string($r) ? $r : json_encode($r, JSON_UNESCAPED_SLASHES)) . "\n");
    }
    fclose($pipes[0]);
    $out = stream_get_contents($pipes[1]);
    $err = stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    proc_close($proc);
    $lines = array_values(array_filter(explode("\n", (string) $out), static fn ($l) => $l !== ''));
    return [array_map(static fn ($l) => json_decode($l, true, 512, JSON_THROW_ON_ERROR), $lines), $err, $scratch, $lines];
}

return [
    'stdio framing: one json response per request, ids echoed, errors as ok:false' => function () {
        [$resps, , , $raw] = sidecar([
            ['id' => 7, 'method' => 'handshake', 'params' => []],
            ['id' => 8, 'method' => 'no_such_method', 'params' => []],
            'this is not json',
            '',
            ['id' => 9, 'method' => 'compute_derived_writes', 'params' => ['snapshot' => ['snapshot_id' => '', 'symbols' => [], 'containers' => []], 'writes' => []]],
        ]);
        T::eq(4, count($resps), 'blank lines are skipped');
        T::eq(['id' => 7, 'ok' => true], ['id' => $resps[0]['id'], 'ok' => $resps[0]['ok']]);
        T::eq('php', $resps[0]['result']['language']);
        T::eq(['id' => 8, 'ok' => false, 'error' => 'unknown method: no_such_method'], $resps[1]);
        T::eq(false, $resps[2]['ok']);
        T::contains('invalid request', $resps[2]['error']);
        T::eq('{"id":9,"ok":true,"result":{"derived_writes":{}}}', $raw[3], 'empty maps encode as {}');
    },
    'import_repo over stdio equals the in-process import and keeps maps as objects' => function () {
        [$resps, , , $raw] = sidecar([['id' => 1, 'method' => 'import_repo', 'params' => ['repo_root' => T::FIXTURE]]]);
        T::eq(true, $resps[0]['ok']);
        T::eq(T::fixture()['snapshot_id'], $resps[0]['result']['snapshot_id']);
        T::contains('"symbols":{"sym_php_', $raw[0]);
        T::contains('"refs":[]', $raw[0], 'empty edge sets are arrays');
    },
    'project_container returns files + byte maps; analyze_symbol returns refs, contract, doc' => function () {
        $snap = T::fixture();
        $post = T::sym($snap, 'Post');
        [$resps] = sidecar([
            ['id' => 1, 'method' => 'project_container', 'params' => ['snapshot' => $snap, 'container_id' => $post['container_id']]],
            ['id' => 2, 'method' => 'analyze_symbol', 'params' => ['snapshot' => $snap, 'symbol_id' => $post['symbol_id']]],
            ['id' => 3, 'method' => 'impacted', 'params' => ['snapshot' => $snap, 'target' => $post['symbol_id']]],
        ]);
        $file = $resps[0]['result']['files']['app/Models/Post.php'];
        T::eq(file_get_contents(T::FIXTURE . '/app/Models/Post.php'), $file);
        $maps = $resps[0]['result']['maps']['app/Models/Post.php'];
        T::eq(null, $maps[0]['symbol_id']);
        T::eq($post['symbol_id'], $maps[1]['symbol_id']);
        T::eq(strlen($file), end($maps)['end_byte']);
        T::eq($post['refs'], $resps[1]['result']['refs']);
        T::eq($post['contract'], $resps[1]['result']['contract']);
        T::contains('A blog post.', $resps[1]['result']['doc']);
        T::true(in_array('sym_php_app_Services_PostService__PostService__publish', $resps[2]['result']['impacted'], true), 'impacted: ' . json_encode($resps[2]['result']['impacted']));
    },
    'parse_symbol on bare declarations' => function () {
        $p = Server::parseSymbol("final class TagService\n{\n    public function tag(string \$t): string\n    {\n        return \$t;\n    }\n}");
        T::eq([true, 'class', 'type', 'TagService', 'exported'], [$p['ok'], $p['kind'], $p['namespace'], $p['display_name'], $p['visibility']]);
        T::contains('public function tag(string $t): string;', $p['contract']['surface']);
        $p = Server::parseSymbol("function excerpt(string \$s): string\n{\n    return \$s;\n}");
        T::eq(['function', 'value', 'excerpt'], [$p['kind'], $p['namespace'], $p['display_name']]);
        $p = Server::parseSymbol("enum Color: string\n{\n    case Red = 'r';\n}");
        T::eq(['enum', 'Color'], [$p['kind'], $p['display_name']]);
        $p = Server::parseSymbol("class Broken\n{\n    public function x(\n}");
        T::eq(false, $p['ok']);
        T::eq(4, $p['syntax_error']['line']);
        $p = Server::parseSymbol("Route::get('/x', fn () => 1);");
        T::eq(['statement', null, 'private'], [$p['kind'], $p['display_name'], $p['visibility']]);
    },
    'classify_compat: identical, compatible additions, breaking removals' => function () {
        $old = Model::contract("class A\n{\n    public function a(int \$x): int;\n}");
        $more = Model::contract("class A\n{\n    public function a(int \$x): int;\n    public function b(): void;\n}");
        $changed = Model::contract("class A\n{\n    public function a(int \$x, int \$y): int;\n}");
        T::eq('Identical', Server::classifyCompat($old, $old));
        T::eq('Compatible', Server::classifyCompat($old, $more));
        T::eq('Breaking', Server::classifyCompat($old, $changed));
    },
    'stdout stays pure json even when php emits warnings' => function () {
        [$resps, $err] = sidecar([
            ['id' => 1, 'method' => 'import_repo', 'params' => ['repo_root' => '/definitely/not/here']],
            ['id' => 2, 'method' => 'handshake', 'params' => []],
        ]);
        T::eq(2, count($resps));
        T::eq(true, $resps[1]['ok']);
        T::true(is_string($err), 'stderr captured');
    },
    'scratch dir is per process, isolated per pid, and removed on stdin EOF' => function () {
        $snap = T::fixture();
        $sv = T::sym($snap, 'PostService');
        [$resps, , $scratch] = sidecar([['id' => 1, 'method' => 'validate_scoped', 'params' => ['snapshot' => $snap, 'to_check' => [$sv['symbol_id']]]]]);
        T::eq([], $resps[0]['result']['diagnostics']);
        T::eq('DynamicPartial', $resps[0]['result']['soundness']);
        T::eq([], glob($scratch . '/scratch-*') ?: [], 'scratch removed at EOF');
        // A dir left by a dead process is swept at startup; a live process's dir is kept.
        $dead = $scratch . '/scratch-abc-999999';
        $live = $scratch . '/scratch-abc-' . getmypid();
        mkdir($dead, 0777, true);
        mkdir($live, 0777, true);
        (static function () use ($scratch): void {
            $bin = dirname(__DIR__, 2) . '/bin/sace-adapter-php';
            $proc = proc_open([PHP_BINARY, $bin], [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes, null, ['SACE_PHP_SCRATCH_DIR' => $scratch, 'PATH' => (string) getenv('PATH')]);
            fclose($pipes[0]);
            stream_get_contents($pipes[1]);
            proc_close($proc);
        })();
        T::true(!is_dir($dead), 'dead-pid scratch swept');
        T::true(is_dir($live), 'live-pid scratch kept');
        rmdir($live);
    },

    'Scratch::rmTree tolerates vanished paths under strict error handler' => function (): void {
        set_error_handler(static function (int $severity, string $message, string $file, int $line): bool {
            if (!(error_reporting() & $severity)) {
                return false;
            }
            throw new \ErrorException($message, 0, $severity, $file, $line);
        });
        try {
            $gone = sys_get_temp_dir() . '/sace-php-gone-' . getmypid() . '-' . uniqid('', true);
            \Sace\PhpAdapter\Scratch::rmTree($gone);
            $dir = sys_get_temp_dir() . '/sace-php-rmtree-' . getmypid() . '-' . uniqid('', true);
            mkdir($dir . '/nested', 0700, true);
            file_put_contents($dir . '/nested/a.php', "<?php\n");
            \Sace\PhpAdapter\Scratch::rmTree($dir);
            T::true(!is_dir($dir), 'nested scratch removed cleanly');
        } finally {
            restore_error_handler();
        }
    },
];
