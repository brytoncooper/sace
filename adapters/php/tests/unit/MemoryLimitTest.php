<?php

declare(strict_types=1);

use Sace\PhpAdapter\MemoryLimit;

/** `memory_limit` the real sidecar reports in its handshake when PHP starts with `$ini`. */
function sidecarMemoryLimit(string $ini, ?string $env): string
{
    $bin = dirname(__DIR__, 2) . '/bin/sace-adapter-php';
    $vars = ['PATH' => (string) getenv('PATH'), 'SACE_PHP_SCRATCH_DIR' => T::tempDir('mem-scratch')];
    if ($env !== null) {
        $vars['SACE_PHP_MEMORY_LIMIT'] = $env;
    }
    $proc = proc_open([PHP_BINARY, '-d', 'memory_limit=' . $ini, $bin], [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes, null, $vars);
    fwrite($pipes[0], json_encode(['id' => 1, 'method' => 'handshake', 'params' => []]) . "\n");
    fclose($pipes[0]);
    $out = (string) stream_get_contents($pipes[1]);
    stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    proc_close($proc);
    return (string) json_decode(trim($out), true)['result']['memory_limit'];
}

return [
    'resolve: raise 128M to 1024M, never lower a higher or unlimited limit, honour SACE_PHP_MEMORY_LIMIT' => function () {
        T::eq('1024M', MemoryLimit::resolve('128M', null), '128M default');
        T::eq('1024M', MemoryLimit::resolve('512M', ''), 'empty env = default');
        T::eq(null, MemoryLimit::resolve('2G', null), '2G untouched');
        T::eq(null, MemoryLimit::resolve('1024M', null), 'already 1024M');
        T::eq(null, MemoryLimit::resolve('-1', null), '-1 untouched');
        T::eq(null, MemoryLimit::resolve('-1', '512M'), '-1 untouched even with the env');
        T::eq('2048M', MemoryLimit::resolve('128M', '2048M'), 'env target');
        T::eq('3G', MemoryLimit::resolve('1G', '3G'), 'env target above a custom limit');
        T::eq(null, MemoryLimit::resolve('4G', '2048M'), 'the env never lowers a higher limit');
        T::eq('-1', MemoryLimit::resolve('128M', '-1'), 'env may lift the limit entirely');
        T::eq('1024M', MemoryLimit::resolve('128M', 'lots'), 'garbage env = default');
        T::eq('1024M', MemoryLimit::resolve('134217728', null), 'plain bytes');
        T::eq(134217728, MemoryLimit::bytes('128M'));
        T::eq(2147483648, MemoryLimit::bytes('2g'));
        T::eq(-1, MemoryLimit::bytes('-1'));
        T::eq(null, MemoryLimit::bytes('nope'));
    },
    'the sidecar raises its own limit at startup' => function () {
        T::eq('1024M', sidecarMemoryLimit('128M', null));
        T::eq('2G', sidecarMemoryLimit('2G', null));
        T::eq('-1', sidecarMemoryLimit('-1', null));
        T::eq('1536M', sidecarMemoryLimit('128M', '1536M'));
        T::eq('4G', sidecarMemoryLimit('4G', '1536M'));
    },
];
