<?php

declare(strict_types=1);

/*
 * End-to-end: the real `sace-mcp` binary serving the Laravel fixture through this adapter.
 *
 *   php tests/e2e/mcp_e2e.php [path/to/sace-mcp]
 *
 * The binary defaults to $SACE_MCP_BIN, then target/release/sace-mcp, target/debug/sace-mcp, then `sace-mcp` on PATH.
 * Uses a fresh temp copy of the fixture and a temp SQLite database.
 */

require dirname(__DIR__) . '/lib.php';

$repoRoot = dirname(__DIR__, 4);
$candidates = array_filter([
    $argv[1] ?? null,
    getenv('SACE_MCP_BIN') ?: null,
    $repoRoot . '/target/release/sace-mcp',
    $repoRoot . '/target/debug/sace-mcp',
]);
$bin = '';
foreach ($candidates as $cand) {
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
    exit(2);
}
$adapter = realpath(dirname(__DIR__, 2) . '/bin/sace-adapter-php');

/** Minimal MCP stdio client. */
final class Mcp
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
        $init = $this->call('initialize', ['protocolVersion' => '2024-11-05', 'capabilities' => new stdClass(), 'clientInfo' => ['name' => 'sace-php-e2e', 'version' => '0.1.0']]);
        T::eq('sace-mcp', $init['serverInfo']['name'] ?? null, 'server name');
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
        T::eq($id, $resp['id'] ?? null, 'jsonrpc id');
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

$checks = 0;
$step = static function (string $label, callable $fn) use (&$checks): void {
    $fn();
    $checks++;
    echo "  ok  {$label}\n";
};

$work = T::tempDir('e2e');
$repo = $work . '/laravel-app';
T::copyTree(T::FIXTURE, $repo);
// Over 64 containers, so the engine sends adapters real closure / projection slices (as on any
// real app) instead of the whole snapshot.
for ($i = 0; $i < 60; $i++) {
    @mkdir($repo . '/app/Filler', 0777, true);
    file_put_contents($repo . "/app/Filler/Filler{$i}.php", "<?php\n\nnamespace App\\Filler;\n\nuse App\\Models\\Post;\n\nfinal class Filler{$i}\n{\n    public function title(Post \$post): string\n    {\n        return (string) \$post->title;\n    }\n}\n");
}
$db = $work . '/php.sace.db';
$export = $work . '/export';
echo "sace-mcp: {$bin}\nadapter:  {$adapter}\n";

$mcp = new Mcp($bin, $adapter, $db, $repo);
$ids = [];
$failed = null;
try {
    $step('tools/list exposes the SACE tool set', function () use ($mcp) {
        $tools = array_column($mcp->call('tools/list', [])['tools'], 'name');
        foreach (['search_symbols', 'read_symbol', 'callers', 'begin_tx', 'write_symbol', 'commit', 'create_symbol', 'rename_symbol', 'export_git'] as $t) {
            T::true(in_array($t, $tools, true), "tool {$t}");
        }
    });

    $step('import_repo: every .php file is a container, welcome.blade.php is skipped', function () use ($mcp, $repo) {
        $paths = array_column($mcp->ok('list_containers')['containers'], 'path');
        $expected = [];
        $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($repo, FilesystemIterator::SKIP_DOTS));
        foreach ($it as $f) {
            $rel = substr($f->getPathname(), strlen($repo) + 1);
            if (str_ends_with($rel, '.php') && !str_ends_with($rel, '.blade.php')) {
                $expected[] = $rel;
            }
        }
        sort($paths);
        sort($expected);
        T::eq($expected, $paths);
        T::true(!in_array('resources/views/welcome.blade.php', $paths, true), 'blade skipped');
        foreach ($mcp->ok('list_containers')['containers'] as $c) {
            T::eq('php', $c['language']);
        }
    });

    $step('search_symbols + read_symbol: class shells and methods are separate symbols', function () use ($mcp, &$ids) {
        $hits = $mcp->ok('search_symbols', ['query' => 'PostService'])['matches'];
        $ids['svc'] = array_values(array_filter($hits, static fn ($h) => $h['name'] === 'PostService'))[0]['symbol_id'];
        T::eq('sym_php_app_Services_PostService__PostService', $ids['svc']);
        $ids['ctl'] = 'sym_php_app_Http_Controllers_PostController__PostController';
        $ids['ctl.ctor'] = $ids['ctl'] . '____construct';
        $ids['ctl.index'] = $ids['ctl'] . '__index';
        $ids['ctl.store'] = $ids['ctl'] . '__store';
        $ids['ctl.publish'] = $ids['ctl'] . '__publish';
        $ids['ctl.destroy'] = $ids['ctl'] . '__destroy';
        $ids['svc.publish'] = $ids['svc'] . '__publish';
        $ids['svc.draft'] = $ids['svc'] . '__createDraft';
        $ids['post'] = 'sym_php_app_Models_Post__Post';
        $ids['slug'] = 'sym_php_app_Services_SlugGenerator__SlugGenerator';
        $ids['assets.index'] = 'sym_php_app_Domains_ProjectAssets_Http_Controllers_ProjectAssetController__ProjectAssetController__index';
        $shell = $mcp->ok('read_symbol', ['symbol_id' => $ids['svc']])['symbol'];
        T::eq('class', $shell['kind']);
        T::notContains('function publish', $shell['body'], 'methods are not inside the class shell');
        $m = $mcp->ok('read_symbol', ['symbol_id' => $ids['svc.publish']])['symbol'];
        T::eq('method', $m['kind']);
        T::eq('PostService::publish', $m['name'] ?? $m['display_name'] ?? null);
        T::true(str_starts_with($m['body'], '    public function publish(Post $post, bool $notify = true): Post'), 'method body keeps its indentation: ' . T::show($m['body']));
        $mig = $mcp->ok('read_symbol', ['symbol_id' => 'sym_php_database_migrations_2026_01_01_000000_create_posts_table____return'])['symbol'];
        T::true(str_starts_with($mig['body'], 'return new class extends Migration'), 'migration body keeps `return new class`');
        $names = static fn (string $q) => array_column($mcp->ok('search_symbols', ['query' => $q])['matches'], 'symbol_id');
        T::eq([$ids['assets.index']], $names('ProjectAssetController::index'), 'Class::method finds exactly the method');
        $handle = $names('handle');
        foreach (['sym_php_app_Domains_ProjectAssets_Actions_ListProjectAssets__ListProjectAssets__handle', 'sym_php_app_Actions_PublishPost__PublishPost__handle'] as $want) {
            T::true(in_array($want, $handle, true), "search `handle` finds {$want}");
        }
        T::true(in_array($ids['ctl.index'], $names('index'), true), 'search `index` finds PostController::index');
    });

    $step('callers at class and method granularity, including domain route files outside routes/', function () use ($mcp, $ids) {
        $callers = static fn ($sid) => array_column($mcp->ok('callers', ['symbol_id' => $sid])['callers'], 'symbol_id');
        $pub = $callers($ids['svc.publish']);
        foreach ([$ids['ctl.store'], $ids['ctl.publish'], 'sym_php_app_Actions_PublishPost__PublishPost__handle'] as $want) {
            T::true(in_array($want, $pub, true), "caller of PostService::publish: {$want} in " . T::show($pub));
        }
        $svc = $callers($ids['svc']);
        T::true(in_array($ids['ctl.ctor'], $svc, true), 'PostController::__construct type-hints PostService');
        T::true(in_array($ids['ctl.store'], $svc, true), 'PostController::store calls into PostService');
        T::true(in_array('sym_php_app_Providers_AppServiceProvider__AppServiceProvider__register', $svc, true), 'container binding');
        T::true(in_array($ids['svc.publish'], $svc, true), 'its own methods (ChildOf)');
        $post = $callers($ids['post']);
        foreach ([$ids['svc.publish'], $ids['ctl.destroy'], 'sym_php_app_Models_User__User__posts', 'sym_php_app_Observers_PostObserver__PostObserver__created', 'sym_php_app_helpers__post_url'] as $want) {
            T::true(in_array($want, $post, true), "caller of Post: {$want}");
        }
        $index = $callers($ids['ctl.index']);
        T::true(in_array('sym_php_routes_api____stmt_3', $index, true), 'apiResource route -> PostController::index');
        T::true(in_array('sym_php_routes_api____stmt_4', $index, true), 'controller group route -> PostController::index');
        $assets = $callers($ids['assets.index']);
        T::true(in_array('sym_php_app_Domains_ProjectAssets_routes____stmt_1', $assets, true), 'domain routes.php (bootstrap then:) -> ProjectAssetController::index');
        T::true(in_array('sym_php_app_Domains_Assets_routes____stmt_1', $assets, true), 'standalone domain route file -> ProjectAssetController::index');
    });

    $step('route contracts carry bootstrap/app.php, provider and in-file prefixes', function () use ($mcp) {
        $contracts = static fn (string $path) => implode("\n", array_column($mcp->ok('read_container', ['path' => $path])['outline'], 'contract'));
        $api = $contracts('routes/api.php');
        foreach ([
            'GET /api/posts -> App\\Http\\Controllers\\PostController@index [posts.index]',
            'POST /api/posts -> App\\Http\\Controllers\\PostController@store [posts.store]',
            'DELETE /api/posts/{post} -> App\\Http\\Controllers\\PostController@destroy [posts.destroy]',
            'POST /api/posts/{post}/publish -> App\\Http\\Controllers\\PostController@publish [posts.publish]',
            'GET /api/health -> App\\Http\\Controllers\\HealthController@__invoke [health]',
            'GET /api/v2/posts -> App\\Http\\Controllers\\PostController@index [v2.posts.index]',
        ] as $route) {
            T::contains($route, $api);
        }
        T::notContains('PUT /api/posts', $api, 'apiResource()->except([update])');
        T::contains('GET /api/project-assets -> App\\Domains\\ProjectAssets\\Http\\Controllers\\ProjectAssetController@index [project-assets.index]', $contracts('app/Domains/ProjectAssets/routes.php'));
        T::contains('POST /api/phone-sync/devices/{device}/sync -> App\\Domains\\PhoneSync\\Http\\Controllers\\SyncController@__invoke [phone-sync.sync]', $contracts('app/Domains/PhoneSync/routes/api.php'));
        T::contains('GET /api/billing/health -> App\\Http\\Controllers\\HealthController@__invoke [billing.health]', $contracts('modules/Billing/routes/api.php'));
        T::contains('GET /v2/assets -> App\\Domains\\ProjectAssets\\Http\\Controllers\\ProjectAssetController@index [assets.index]', $contracts('app/Domains/Assets/routes.php'));
    });

    $reject = static function (string $sid, string $body, string $needle) use ($mcp): void {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $staged = $mcp->ok('write_symbol', ['tx_id' => $tx, 'symbol_id' => $sid, 'body' => $body]);
        $commit = $mcp->tool('commit', ['tx_id' => $tx]);
        T::eq(false, $commit['ok'], 'commit must be rejected: ' . T::show($commit));
        T::contains('validation failed', (string) ($commit['result']['error'] ?? ''));
        T::contains($needle, T::show($commit['result']['diagnostics'] ?? []) . T::show($staged['advisory_diagnostics'] ?? []));
        $mcp->tool('abort', ['tx_id' => $tx]);
    };
    $body = static fn (string $sid): string => $mcp->ok('read_symbol', ['symbol_id' => $sid])['symbol']['body'];

    $step('write_symbol on one method (PostController::destroy) commits', function () use ($mcp, $ids, $body) {
        $new = T::swap($body($ids['ctl.destroy']), 'return response()->json(null, 204);', "return response()->json(['deleted' => \$post->id], 200);");
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $staged = $mcp->ok('write_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['ctl.destroy'], 'body' => $new]);
        T::eq([], $staged['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'return the deleted id']);
    });

    $step('two transactions from one base edit PostController::index and ::store; both commit, no conflict', function () use ($mcp, $ids, $body) {
        $index = T::swap($body($ids['ctl.index']), "\$request->integer('per_page', 15)", "\$request->integer('per_page', 20)");
        $store = T::swap($body($ids['ctl.store']), 'return response()->json($post, 201);', "return response()->json(\$post, 201)->header('X-Draft', '1');");
        $a = $mcp->ok('begin_tx', ['agent_id' => 'agent-a'])['tx_id'];
        $b = $mcp->ok('begin_tx', ['agent_id' => 'agent-b'])['tx_id'];
        T::eq([], $mcp->ok('write_symbol', ['tx_id' => $a, 'symbol_id' => $ids['ctl.index'], 'body' => $index])['advisory_diagnostics']);
        T::eq([], $mcp->ok('write_symbol', ['tx_id' => $b, 'symbol_id' => $ids['ctl.store'], 'body' => $store])['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $a, 'message' => 'page size']);
        $mcp->ok('commit', ['tx_id' => $b, 'message' => 'draft header']);
        T::contains("per_page', 20", $body($ids['ctl.index']));
        T::contains("X-Draft", $body($ids['ctl.store']));
    });

    $step('a syntax error in a method is rejected at the right line', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.destroy'], T::swap($body($ids['ctl.destroy']), '$post->delete();', '$post->delete(;'), 'syntax error');
    });

    $step('calling a nonexistent App\\Services\\GhostService is rejected', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.destroy'], T::swap($body($ids['ctl.destroy']), '$post->delete();', "\\App\\Services\\GhostService::purge(\$post);\n        \$post->delete();"), 'undefined class App\\\\Services\\\\GhostService');
    });

    $step('wrong arity on PostService::publish is rejected', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.publish'], T::swap($body($ids['ctl.publish']), '$this->posts->publish($post)', '$this->posts->publish()'), 'too few arguments to App\\\\Services\\\\PostService::publish()');
    });

    $step('a breaking signature change on PostService::publish is rejected because of its stale caller', function () use ($ids, $reject, $body) {
        $reject($ids['svc.publish'], T::swap($body($ids['svc.publish']), 'public function publish(Post $post, bool $notify = true): Post', 'public function publish(Post $post, User $by, bool $notify = true): Post'), $ids['ctl.publish']);
    });

    $step('changing the promoted property type in PostController::__construct re-validates PostController::store', function () use ($ids, $reject, $body) {
        $reject($ids['ctl.ctor'], T::swap($body($ids['ctl.ctor']), 'private readonly PostService $posts', 'private readonly \\App\\Services\\SlugGenerator $posts'), $ids['ctl.store']);
    });

    $step('create_symbol adds a method to an existing class after PostController::index', function () use ($mcp, &$ids) {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $made = $mcp->ok('create_symbol', ['tx_id' => $tx, 'path' => 'app/Http/Controllers/PostController.php', 'after_symbol_id' => $ids['ctl.index'], 'body' => "    public function count(): JsonResponse\n    {\n        return response()->json(['count' => Post::query()->count()]);\n    }"]);
        T::eq([], $made['advisory_diagnostics']);
        T::eq('method', $made['kind']);
        T::eq($ids['ctl'] . '__count', $made['symbol_id'], 'importer-scheme id');
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'count']);
        $ids['ctl.count'] = $made['symbol_id'];
    });

    $step('create_container + create_symbol (class with PSR-4 namespace, helper function) commit', function () use ($mcp, $ids) {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $mcp->ok('create_container', ['tx_id' => $tx, 'path' => 'app/Services/TagService.php']);
        $made = $mcp->ok('create_symbol', ['tx_id' => $tx, 'path' => 'app/Services/TagService.php', 'body' => "class TagService\n{\n    public function __construct(private SlugGenerator \$slugs)\n    {\n    }\n\n    public function normalize(string \$tag): string\n    {\n        return \$this->slugs->generate(\$tag);\n    }\n}"]);
        T::eq([], $made['advisory_diagnostics']);
        T::eq('class', $made['kind']);
        T::true(in_array($ids['slug'] . ':Calls', array_map(static fn ($e) => $e['to'] . ':' . $e['kind'], $made['refs']), true), 'new class edges resolved against the PSR-4 namespace: ' . T::show($made['refs']));
        $helper = $mcp->ok('create_symbol', ['tx_id' => $tx, 'path' => 'app/helpers.php', 'body' => "function excerpt(string \$text, int \$limit = 100): string\n{\n    return mb_strimwidth(\$text, 0, \$limit, '...');\n}"]);
        T::eq('function', $helper['kind']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'tags']);
    });

    $step('rename_symbol SlugGenerator -> Slugger updates every caller and commits', function () use ($mcp, $ids) {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $r = $mcp->ok('rename_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['slug'], 'new_name' => 'Slugger']);
        $updated = array_column($r['updated_callers'], 'name');
        sort($updated);
        T::eq(['PostService::__construct', 'TagService'], $updated);
        T::eq([], $r['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'rename']);
        T::contains('class Slugger', $mcp->ok('read_symbol', ['symbol_id' => $ids['slug']])['symbol']['body']);
    });

    $step('rename_symbol on a method: PostService::createDraft -> draft renames the definition and the typed call in PostController::store', function () use ($mcp, $ids, $body) {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $r = $mcp->ok('rename_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['svc.draft'], 'new_name' => 'draft']);
        T::eq(['PostController::store'], array_column($r['updated_callers'], 'name'));
        T::eq([], $r['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'rename method']);
        T::contains('public function draft(User $author', $body($ids['svc.draft']));
        T::contains('$this->posts->draft($request->user()', $body($ids['ctl.store']));
        T::true(in_array($ids['ctl.store'], array_column($mcp->ok('callers', ['symbol_id' => $ids['svc.draft']])['callers'], 'symbol_id'), true), 'callers(draft) still has PostController::store');
    });

    $step('a second rename of that method (bare display name `draft`) still renames definition and caller', function () use ($mcp, $ids, $body) {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $r = $mcp->ok('rename_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['svc.draft'], 'new_name' => 'makeDraft']);
        T::eq(['PostController::store'], array_column($r['updated_callers'], 'name'));
        T::eq([], $r['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'rename method again']);
        T::contains('public function makeDraft(User $author', $body($ids['svc.draft']));
        T::contains('$this->posts->makeDraft($request->user()', $body($ids['ctl.store']));
    });

    $step('rename a method created through SACE (PostController::count -> total), then delete it', function () use ($mcp, $ids, $body) {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $r = $mcp->ok('rename_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['ctl.count'], 'new_name' => 'total']);
        T::eq([], $r['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'rename created method']);
        T::contains('public function total(): JsonResponse', $body($ids['ctl.count']));
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $mcp->ok('delete_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['ctl.count']]);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'delete method']);
        $file = $mcp->ok('read_container', ['path' => 'app/Http/Controllers/PostController.php']);
        T::true(!in_array($ids['ctl.count'], array_column($file['outline'], 'symbol_id'), true), 'deleted method left the outline');
    });

    $step('rename a method after renaming its class (Slugger, formerly SlugGenerator, ::generate -> make)', function () use ($mcp, $ids, $body) {
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $r = $mcp->ok('rename_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['slug'] . '__generate', 'new_name' => 'make']);
        $updated = array_column($r['updated_callers'], 'name');
        sort($updated);
        T::eq(['TagService', 'makeDraft'], $updated);
        T::eq([], $r['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'rename after class rename']);
        T::contains('public function make(string $title', $body($ids['slug'] . '__generate'));
        T::contains("'slug' => \$this->slugs->make(\$title)", $body($ids['svc.draft']));
    });

    $step('update_container_imports adds a `use` line; the short name resolves, links and commits', function () use ($mcp, $ids, $body) {
        $tag = array_values(array_filter($mcp->ok('search_symbols', ['query' => 'TagService'])['matches'], static fn ($h) => $h['name'] === 'TagService'))[0]['symbol_id'];
        $ctl = $mcp->ok('read_symbol', ['symbol_id' => $ids['ctl.destroy']]);
        $tx = $mcp->ok('begin_tx')['tx_id'];
        $mcp->ok('update_container_imports', ['tx_id' => $tx, 'container_id' => $ctl['symbol']['container_id'], 'add' => ['use App\\Services\\TagService;']]);
        $new = T::swap($ctl['symbol']['body'], '$post->delete();', "(new TagService(new \\App\\Services\\Slugger()))->normalize(\$post->title);\n        \$post->delete();");
        $staged = $mcp->ok('write_symbol', ['tx_id' => $tx, 'symbol_id' => $ids['ctl.destroy'], 'body' => $new]);
        T::eq([], $staged['advisory_diagnostics']);
        $mcp->ok('commit', ['tx_id' => $tx, 'message' => 'use TagService']);
        $refs = array_map(static fn ($e) => $e['to'] . ':' . $e['kind'], $mcp->ok('read_symbol', ['symbol_id' => $ids['ctl.destroy']])['symbol']['refs']);
        T::true(in_array($tag . ':Instantiates', $refs, true), 'edge to the SACE-created class: ' . T::show($refs));
        T::true(in_array($ids['ctl.destroy'], array_column($mcp->ok('callers', ['symbol_id' => $tag])['callers'], 'symbol_id'), true), 'callers(TagService) has PostController::destroy');
    });

    $step('export_git: every exported .php file opens with <?php and passes php -l; untouched files are byte-identical', function () use ($mcp, $repo, $export) {
        $mcp->ok('export_git', ['out_dir' => $export]);
        $count = 0;
        $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($export, FilesystemIterator::SKIP_DOTS));
        foreach ($it as $f) {
            if (!str_ends_with($f->getFilename(), '.php')) {
                continue;
            }
            $count++;
            $text = (string) file_get_contents($f->getPathname());
            T::true(str_starts_with($text, '<?php'), 'opens with <?php: ' . $f->getPathname());
            exec(escapeshellarg(PHP_BINARY) . ' -l ' . escapeshellarg($f->getPathname()) . ' 2>&1', $out, $code);
            T::eq(0, $code, 'php -l ' . $f->getPathname() . ': ' . implode("\n", $out));
            $rel = substr($f->getPathname(), strlen($export) + 1);
            $changed = ['app/Http/Controllers/PostController.php', 'app/Services/PostService.php', 'app/Services/SlugGenerator.php', 'app/Services/TagService.php', 'app/helpers.php'];
            if (!in_array($rel, $changed, true)) {
                T::eq((string) file_get_contents($repo . '/' . $rel), $text, "untouched file byte-identical: {$rel}");
            }
        }
        $source = 0;
        $it2 = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($repo, FilesystemIterator::SKIP_DOTS));
        foreach ($it2 as $f2) {
            $source += str_ends_with($f2->getFilename(), '.php') && !str_ends_with($f2->getFilename(), '.blade.php') ? 1 : 0;
        }
        T::eq($source + 1, $count, 'every imported file plus the new TagService.php is exported');
        $tag = (string) file_get_contents($export . '/app/Services/TagService.php');
        T::eq("<?php\n\nnamespace App\\Services;\n\nclass TagService\n{\n    public function __construct(private Slugger \$slugs)\n    {\n    }\n\n    public function normalize(string \$tag): string\n    {\n        return \$this->slugs->make(\$tag);\n    }\n}\n", $tag);
        $svcFile = (string) file_get_contents($export . '/app/Services/PostService.php');
        T::contains('private Slugger $slugs,', $svcFile);
        T::contains('public function makeDraft(User $author, string $title, string $body): Post', $svcFile);
        T::contains('$this->slugs->make($title)', $svcFile);
        T::contains("function excerpt(string \$text, int \$limit = 100): string", (string) file_get_contents($export . '/app/helpers.php'));
        $ctlFile = (string) file_get_contents($export . '/app/Http/Controllers/PostController.php');
        T::contains("return response()->json(['deleted' => \$post->id], 200);", $ctlFile);
        T::contains("use Illuminate\\Support\\Facades\\Gate;\nuse App\\Services\\TagService;\n\nclass PostController extends Controller", $ctlFile);
        // Every method edit landed in place (the created method was renamed, then deleted).
        $expected = (string) file_get_contents($repo . '/app/Http/Controllers/PostController.php');
        $expected = T::swap($expected, "use Illuminate\\Support\\Facades\\Gate;\n", "use Illuminate\\Support\\Facades\\Gate;\nuse App\\Services\\TagService;\n");
        $expected = T::swap($expected, "\$request->integer('per_page', 15)", "\$request->integer('per_page', 20)");
        $expected = T::swap($expected, '$this->posts->createDraft(', '$this->posts->makeDraft(');
        $expected = T::swap($expected, 'return response()->json($post, 201);', "return response()->json(\$post, 201)->header('X-Draft', '1');");
        $expected = T::swap($expected, '$post->delete();', "(new TagService(new \\App\\Services\\Slugger()))->normalize(\$post->title);\n        \$post->delete();");
        $expected = T::swap($expected, 'return response()->json(null, 204);', "return response()->json(['deleted' => \$post->id], 200);");
        T::eq($expected, $ctlFile, 'PostController.php: exactly the method edits, nothing else');
        T::true(str_starts_with((string) file_get_contents($export . '/database/migrations/2026_01_01_000000_create_posts_table.php'), "<?php\n\nuse Illuminate\\Database\\Migrations\\Migration;"), 'migration exported intact');
    });

    $step('the exported tree re-imports with the same declarations', function () use ($export, $repo) {
        copy($repo . '/composer.json', $export . '/composer.json');
        $snap = T::import($export);
        foreach (['TagService', 'Slugger', 'Slugger::make', 'PostService', 'PostService::makeDraft', 'excerpt', 'post_url', '__return'] as $name) {
            T::sym($snap, $name);
        }
        T::eq([], T::validate($snap, array_keys($snap['symbols'])), 'exported tree validates clean');
    });

    $step('gc_sweep leaves no open transactions', function () use ($mcp) {
        T::eq(0, $mcp->ok('gc_sweep')['active_txs']);
    });
} catch (Throwable $e) {
    $failed = $e;
} finally {
    $mcp->close();
}

if ($failed === null) {
    $step('restart on the same SQLite DB keeps HEAD and the committed edits', function () use ($bin, $adapter, $db, $repo) {
        $again = new Mcp($bin, $adapter, $db, $repo);
        try {
            T::contains('class Slugger', $again->ok('read_symbol', ['symbol_id' => 'sym_php_app_Services_SlugGenerator__SlugGenerator'])['symbol']['body']);
            $log = $again->ok('log_commits');
            T::true(count($log['commits'] ?? []) >= 4, 'import + 3 commits kept: ' . T::show($log));
        } finally {
            $again->close();
        }
    });
}

T::cleanupTemp();
if ($failed !== null) {
    fwrite(STDERR, "\nE2E FAILED: " . $failed->getMessage() . "\n  at " . $failed->getFile() . ':' . $failed->getLine() . "\n");
    exit(1);
}
echo "\n{$checks} end-to-end checks passed\n";
