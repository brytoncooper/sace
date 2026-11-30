<?php

declare(strict_types=1);

/*
 * End-to-end bulk move: the real `sace-mcp` binary + this adapter move 5 Laravel files into
 * `app/Domains/Blog` with ONE `move_containers` call, commit atomically, export, `php -l`
 * every file and re-import the export with 0 diagnostics.
 *
 *   php tests/e2e/move_e2e.php [path/to/sace-mcp]
 *
 * The binary defaults to $SACE_MCP_BIN, then target/release/sace-mcp, target/debug/sace-mcp,
 * then `sace-mcp` on PATH. Uses a fresh temp copy of the fixture and a temp SQLite database.
 */

require dirname(__DIR__) . '/lib.php';

/** Minimal MCP stdio client. */
final class MoveMcp
{
    private $proc;
    private array $pipes = [];
    private int $id = 0;

    public function __construct(string $bin, string $adapter, string $db, string $repo)
    {
        $cmd = [$bin, '--db', $db, '--adapter', 'php=' . PHP_BINARY . ',' . $adapter, '--import', $repo];
        $this->proc = proc_open($cmd, [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => STDERR], $this->pipes);
        if (!is_resource($this->proc)) {
            throw new RuntimeException('cannot start sace-mcp');
        }
        $this->call('initialize', ['protocolVersion' => '2024-11-05', 'capabilities' => new stdClass(), 'clientInfo' => ['name' => 'sace-php-move-e2e', 'version' => '0.1.0']]);
        fwrite($this->pipes[0], json_encode(['jsonrpc' => '2.0', 'method' => 'notifications/initialized', 'params' => new stdClass()]) . "\n");
    }

    public function call(string $method, array $params): array
    {
        $id = ++$this->id;
        fwrite($this->pipes[0], json_encode(['jsonrpc' => '2.0', 'id' => $id, 'method' => $method, 'params' => $params], JSON_UNESCAPED_SLASHES) . "\n");
        $line = fgets($this->pipes[1]);
        if ($line === false) {
            throw new RuntimeException("sace-mcp closed stdout during {$method}");
        }
        $resp = json_decode($line, true, 512, JSON_THROW_ON_ERROR);
        T::true(!isset($resp['error']), "{$method}: jsonrpc error " . json_encode($resp['error'] ?? null));
        return $resp['result'];
    }

    public function tool(string $name, array $args = []): array
    {
        $res = $this->call('tools/call', ['name' => $name, 'arguments' => $args === [] ? new stdClass() : $args]);
        return json_decode($res['content'][0]['text'], true, 512, JSON_THROW_ON_ERROR);
    }

    public function ok(string $name, array $args = []): array
    {
        $r = $this->tool($name, $args);
        T::true(($r['ok'] ?? false) === true, "`{$name}` failed: " . T::show($r));
        return $r['result'];
    }

    public function close(): void
    {
        fclose($this->pipes[0]);
        fclose($this->pipes[1]);
        proc_close($this->proc);
    }
}

/** The whole scenario; returns the process exit code. */
function move_e2e_main(array $argv): int
{
    $repoRoot = dirname(__DIR__, 4);
    $bin = '';
    foreach (array_filter([$argv[1] ?? null, getenv('SACE_MCP_BIN') ?: null, $repoRoot . '/target/release/sace-mcp', $repoRoot . '/target/debug/sace-mcp']) as $cand) {
        if (is_file($cand)) {
            $bin = $cand;
            break;
        }
    }
    if ($bin === '') {
        $bin = trim((string) shell_exec('command -v sace-mcp'));
    }
    if ($bin === '' || !is_file($bin)) {
        fwrite(STDERR, "sace-mcp binary not found (pass it as the first argument or set SACE_MCP_BIN)\n");
        return 2;
    }
    $adapter = realpath(dirname(__DIR__, 2) . '/bin/sace-adapter-php');

    $checks = 0;
    $step = static function (string $label, callable $fn) use (&$checks): void {
        $fn();
        $checks++;
        echo "  ok  {$label}\n";
    };

    $work = T::tempDir('move-e2e');
    $repo = $work . '/laravel-app';
    T::copyTree(T::FIXTURE, $repo);
    // A Blade template and a runtime class-name builder the move must report (never rewrite).
    @mkdir($repo . '/resources/views/posts', 0777, true);
    file_put_contents($repo . '/resources/views/posts/show.blade.php', "@use('App\\Models\\Post')\n@inject('slugs', 'App\\Services\\SlugGenerator')\n<h1>{{ \$post->title }}</h1>\n");
    @mkdir($repo . '/app/Support', 0777, true);
    file_put_contents($repo . '/app/Support/ServiceLocator.php', "<?php\n\nnamespace App\\Support;\n\nfinal class ServiceLocator\n{\n    public function make(string \$type): object\n    {\n        \$class = 'App\\\\Services\\\\' . \$type;\n        return new \$class();\n    }\n}\n");
    // Over 64 containers, so the engine hands adapters closure slices for analysis / validation.
    for ($i = 0; $i < 40; $i++) {
        @mkdir($repo . '/app/Filler', 0777, true);
        file_put_contents($repo . "/app/Filler/Filler{$i}.php", "<?php\n\nnamespace App\\Filler;\n\nuse App\\Models\\Post;\n\nfinal class Filler{$i}\n{\n    public function title(Post \$post): string\n    {\n        return (string) \$post->title;\n    }\n}\n");
    }
    $db = $work . '/move.sace.db';
    $export = $work . '/export';
    echo "sace-mcp: {$bin}\nadapter:  {$adapter}\n";

    $moves = [
        ['from_path' => 'app/Models/Post.php', 'to_path' => 'app/Domains/Blog/Models/Post.php'],
        ['from_path' => 'app/Observers/PostObserver.php', 'to_path' => 'app/Domains/Blog/Observers/PostObserver.php'],
        ['from_path' => 'app/Services/PostService.php', 'to_path' => 'app/Domains/Blog/Services/PostService.php'],
        ['from_path' => 'app/Services/SlugGenerator.php', 'to_path' => 'app/Domains/Blog/Services/SlugGenerator.php'],
        ['from_path' => 'app/Actions/PublishPost.php', 'to_path' => 'app/Domains/Blog/Actions/PublishPost.php'],
    ];

    $mcp = new MoveMcp($bin, $adapter, $db, $repo);
    $failed = null;
    try {
        $step('tools/list exposes move_containers and plan_move_containers', function () use ($mcp) {
            $tools = array_column($mcp->call('tools/list', [])['tools'], 'name');
            T::true(in_array('move_containers', $tools, true) && in_array('plan_move_containers', $tools, true), 'move tools listed');
        });

        $tx = $mcp->ok('begin_tx')['tx_id'];

        $step('plan_move_containers: 5 renames, caller rewrites, Blade / dynamic / Eloquent reports, nothing staged', function () use ($mcp, $tx, $moves) {
            $r = $mcp->ok('plan_move_containers', ['tx_id' => $tx, 'moves' => $moves]);
            T::eq(false, $r['staged']);
            $plan = $r['plan'];
            T::eq(5, count($plan['container_renames']));
            $post = array_values(array_filter($plan['container_renames'], static fn ($c) => $c['to_path'] === 'app/Domains/Blog/Models/Post.php'))[0];
            T::true(in_array('namespace App\\Domains\\Blog\\Models;', $post['external_imports'], true), T::show($post['external_imports']));
            T::true(in_array('use App\\Models\\User;', $post['external_imports'], true), 'staying sibling User now imported');
            $paths = array_column($plan['file_rewrites'], 'path');
            foreach (['app/Http/Controllers/PostController.php', 'app/Models/User.php', 'app/Providers/AppServiceProvider.php', 'database/factories/PostFactory.php', 'tests/Feature/PostTest.php', 'app/Filler/Filler0.php'] as $p) {
                T::true(in_array($p, $paths, true), "caller {$p} rewritten: " . T::show($paths));
            }
            $blade = array_values(array_filter($plan['external_file_edits'], static fn ($e) => $e['path'] === 'resources/views/posts/show.blade.php'));
            T::eq(["@use('App\\Domains\\Blog\\Models\\Post')", "@inject('slugs', 'App\\Domains\\Blog\\Services\\SlugGenerator')"], array_column($blade, 'after'));
            $dyn = array_values(array_filter($plan['dynamic_string_warnings'], static fn ($w) => $w['path'] === 'app/Support/ServiceLocator.php'));
            T::eq(1, count($dyn), T::show($plan['dynamic_string_warnings']));
            T::eq(9, $dyn[0]['line']);
            T::contains("'App\\\\Services\\\\' . \$type", $dyn[0]['snippet']);
            $rt = array_map(static fn ($w) => $w['symbol'] . ':' . $w['kind'], $plan['runtime_persistence_warnings']);
            T::true(in_array('App\\Domains\\Blog\\Models\\Post:eloquent_model', $rt, true), T::show($rt));
        });

        $step('move_containers stages the whole bulk move in one call with 0 advisory diagnostics', function () use ($mcp, $tx, $moves) {
            $r = $mcp->ok('move_containers', ['tx_id' => $tx, 'moves' => $moves]);
            T::eq(true, $r['staged']);
            T::eq([], $r['advisory_diagnostics'], 'whole-tx validation');
            T::eq(5, count($r['moved_containers']));
        });

        $step('commit validates and lands the bulk move atomically', function () use ($mcp, $tx) {
            $c = $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'Move the blog into app/Domains/Blog']);
            T::true(isset($c['commit_id']), T::show($c));
            $paths = array_column($mcp->ok('list_containers')['containers'], 'path');
            foreach (['app/Domains/Blog/Models/Post.php', 'app/Domains/Blog/Services/PostService.php', 'app/Domains/Blog/Actions/PublishPost.php'] as $p) {
                T::true(in_array($p, $paths, true), "{$p} exists");
            }
            foreach (['app/Models/Post.php', 'app/Services/SlugGenerator.php', 'app/Observers/PostObserver.php'] as $p) {
                T::true(!in_array($p, $paths, true), "{$p} gone");
            }
            // Symbol ids survive the move (callers and history keep pointing at them).
            $sym = $mcp->ok('read_symbol', ['symbol_id' => 'sym_php_app_Models_Post__Post']);
            T::contains('class Post extends Model', $sym['symbol']['body']);
        });

        $step('export_git: every file passes php -l; the export re-imports with 0 diagnostics', function () use ($mcp, $repo, $export) {
            $mcp->ok('export_git', ['out_dir' => $export]);
            T::true(!is_file($export . '/app/Models/Post.php'), 'old file not exported');
            T::contains('namespace App\\Domains\\Blog\\Models;', (string) file_get_contents($export . '/app/Domains/Blog/Models/Post.php'));
            T::contains('use App\\Domains\\Blog\\Models\\Post;', (string) file_get_contents($export . '/app/Http/Controllers/PostController.php'));
            $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($export, FilesystemIterator::SKIP_DOTS));
            $n = 0;
            foreach ($it as $f) {
                if (!str_ends_with($f->getFilename(), '.php') || str_ends_with($f->getFilename(), '.blade.php')) {
                    continue;
                }
                exec(escapeshellarg(PHP_BINARY) . ' -l ' . escapeshellarg($f->getPathname()) . ' 2>&1', $out, $code);
                T::eq(0, $code, 'php -l ' . $f->getPathname() . ': ' . implode("\n", $out));
                $n++;
            }
            T::true($n > 60, "linted {$n} files");
            copy($repo . '/composer.json', $export . '/composer.json');
            $snap = T::import($export);
            T::eq('', T::messages(T::validate($snap, array_keys($snap['symbols']))), 'exported tree validates clean');
        });

        $step('gc_sweep leaves no open transactions', function () use ($mcp) {
            T::eq(0, $mcp->ok('gc_sweep')['active_txs']);
        });
    } catch (Throwable $e) {
        $failed = $e;
    } finally {
        $mcp->close();
    }

    T::cleanupTemp();
    if ($failed !== null) {
        fwrite(STDERR, "\nMOVE E2E FAILED: " . $failed->getMessage() . "\n  at " . $failed->getFile() . ':' . $failed->getLine() . "\n");
        return 1;
    }
    echo "\n{$checks} move end-to-end checks passed\n";
    return 0;
}

exit(move_e2e_main($argv));
